//! Preflight and apply index and worktree transitions through held anchors.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Write},
};

use crate::inspection::validate_path;

use rgit_kernel::{
    index::{self, Entry, Version},
    oid::{HashKind, ObjectKind, Oid},
    tree::{self, TreeMode},
};
use sha2::{Digest, Sha256};

use crate::{
    Error,
    fsx::{Anchor, Kind, Meta},
    store::odb::ObjectDatabase,
};

use super::{
    LockFile,
    branch::{
        HEAD, Head, LocalRepository, WorkflowError, boxed, branch_name, direct, headers, join,
        parents, parse_oid, preflight_path, publish_logged, read, read_commit,
    },
    failpoint,
    object::unique_suffix,
    refs::create_ref_dirs,
};

const INDEX_LIMIT: usize = 128 * 1024 * 1024;
const DATA_LIMIT: usize = 512 * 1024 * 1024;

pub enum SwitchTarget<'a> {
    Existing(&'a [u8]),
    New { name: &'a [u8], start: &'a [u8] },
    Detached(&'a [u8]),
}

impl LocalRepository {
    pub fn switch(&self, target: SwitchTarget<'_>) -> Result<(), Error> {
        self.preflight()?;
        let wt = self.workdir()?;
        let old = self.head()?;
        let old_id = self.head_oid(&old)?;
        let (new, id, create) = match target {
            SwitchTarget::Existing(short) => {
                let name = branch_name(short)?;
                let id = self
                    .direct_ref(&name)?
                    .ok_or_else(|| WorkflowError::MissingBranch(name.clone()))?;
                (Head::Branch(name), id, false)
            }
            SwitchTarget::New { name, start } => {
                let name = branch_name(name)?;
                self.preflight_new_branch(&name)?;
                (Head::Branch(name), self.resolve_commit(start)?, true)
            }
            SwitchTarget::Detached(revision) => {
                let id = self.resolve_commit(revision)?;
                (Head::Detached(id), id, false)
            }
        };
        let snapshot = IndexSnapshot::read(&self.git)?;
        let input = snapshot.decode(self)?;
        let source = self.tree(old_id)?;
        let target = self.tree(Some(id))?;
        let updates = source
            .keys()
            .chain(target.keys())
            .filter(|path| source.get(*path) != target.get(*path))
            .cloned()
            .collect::<BTreeSet<_>>();
        let staged = indexed(&input.entries)?;
        for path in &updates {
            if staged.get(path) != source.get(path) {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
        }
        let mut next = input
            .entries
            .iter()
            .copied()
            .filter(|entry| !updates.contains(entry.path))
            .collect::<Vec<_>>();
        next.extend(
            updates
                .iter()
                .filter_map(|path| target.get(path).map(|leaf| entry(path, *leaf))),
        );
        next.sort_unstable_by_key(|entry| entry.path);
        validate_names(self, next.iter().map(|entry| entry.path))?;
        let bytes = encode_index(self.hash(), &next)?;
        let db = self.store.object_database().map_err(boxed)?;
        let checkout = Checkout::new(self, Some(wt), &source, &target, &updates, true, &db)?;

        preflight_path(&self.git, b"logs/HEAD")?;
        let signature = self.log_identity()?;
        let guard = self.worktrees_lock()?;
        let mut head_lock = LockFile::acquire_at(&self.git, HEAD)?;
        let mut index_lock = LockFile::acquire_at(&self.git, b"index")?;
        self.check_head(&old, old_id)?;
        snapshot.confirm(&self.git)?;
        let mut branch_lock = match &new {
            Head::Branch(name) => {
                self.require_unused(name, old == new)?;
                if create {
                    self.prepare_branch(name)?;
                }
                Some(self.lock_branch(name, (!create).then_some(id))?)
            }
            Head::Detached(_) => None,
        };
        let source_lock = match &old {
            Head::Branch(name) if old != new && old_id.is_some() => {
                Some(self.lock_branch(name, old_id)?)
            }
            _ => None,
        };
        let packed_lock = LockFile::acquire_at(&self.common, b"packed-refs")?;
        head_lock.write_all(&new.encode()?)?;
        head_lock.sync_content()?;
        index_lock.write_all(&bytes)?;
        index_lock.sync_content()?;
        create_ref_dirs(&self.git, b"logs/HEAD")?;
        if create && let Some(lock) = &mut branch_lock {
            lock.write_all(&direct(id)?)?;
            lock.sync_content()?;
        }
        failpoint("switch.before-worktree")?;
        self.check_head(&old, old_id)?;
        snapshot.confirm(&self.git)?;
        guard.confirm_ownership()?;
        head_lock.confirm_ownership()?;
        index_lock.confirm_ownership()?;
        packed_lock.confirm_ownership()?;
        if let Head::Branch(name) = &new {
            self.check_branch(name, (!create).then_some(id))?;
            self.require_unused(name, old == new)?;
        }
        if let Some(lock) = &branch_lock {
            lock.confirm_ownership()?;
        }
        if let Some(lock) = &source_lock {
            lock.confirm_ownership()?;
        }
        checkout.apply(wt, None)?;
        let finish = || {
            failpoint("switch.after-worktree")?;
            index_lock.publish_synced()?;
            failpoint("switch.after-index")?;
            guard.confirm_ownership()?;
            head_lock.confirm_ownership()?;
            if create && let (Head::Branch(name), Some(lock)) = (&new, branch_lock) {
                lock.confirm_ownership()?;
                self.append_log(
                    &self.common,
                    name,
                    None,
                    id,
                    &signature,
                    b"branch: created by switch",
                )?;
                publish_logged(lock)?;
            }
            self.append_log(&self.git, HEAD, old_id, id, &signature, b"checkout: switch")?;
            publish_logged(head_lock)
        };
        finish().map_err(|source| {
            WorkflowError::Interrupted {
                stage: "switch worktree prepared; reset --hard to the desired commit to recover",
                source,
            }
            .into()
        })
    }

    pub(super) fn tree(&self, id: Option<Oid>) -> Result<Tree, Error> {
        let Some(id) = id else { return Ok(Tree::new()) };
        let db = self.store.object_database().map_err(boxed)?;
        let data = read_commit(&db, id)?.data;
        let mut header = headers(&data, b"tree ");
        let root = parse_oid(
            self.hash(),
            header
                .next()
                .ok_or(WorkflowError::Malformed("commit tree"))?,
        )?;
        if header.next().is_some() {
            return Err(WorkflowError::Malformed("duplicate commit tree").into());
        }
        self.sync_object(id)?;
        self.flatten_tree(&db, root)
    }

    pub(super) fn flatten_tree(&self, db: &ObjectDatabase, root: Oid) -> Result<Tree, Error> {
        let mut leaves = BTreeMap::new();
        let mut pending = vec![(Vec::new(), root, 0)];
        let mut count = 0;
        while let Some((prefix, oid, depth)) = pending.pop() {
            if depth >= 128 || count >= 1_000_000 {
                return Err(WorkflowError::Limit("checkout tree").into());
            }
            self.sync_object(oid)?;
            let object = db.read(oid).map_err(boxed)?;
            if object.kind != ObjectKind::Tree {
                return Err(WorkflowError::Malformed("tree type").into());
            }
            for entry in tree::decode(&object.data, self.hash())? {
                count += 1;
                let path = join(&prefix, entry.name);
                let mode = match entry.mode {
                    TreeMode::Tree => {
                        pending.push((path, entry.oid, depth + 1));
                        continue;
                    }
                    TreeMode::File => 0o100644,
                    TreeMode::Executable => 0o100755,
                    TreeMode::Symlink => 0o120000,
                    TreeMode::Gitlink => {
                        return Err(Error::UnsupportedCapability("gitlink checkout"));
                    }
                };
                leaves.insert(
                    path,
                    Leaf {
                        mode,
                        oid: entry.oid,
                    },
                );
            }
        }
        validate_names(self, leaves.keys().map(Vec::as_slice))?;
        Ok(leaves)
    }
}

pub(super) use rgit_kernel::merge::Entry as Leaf;

pub(super) type Tree = BTreeMap<Vec<u8>, Leaf>;

pub(super) struct IndexSnapshot(Option<Vec<u8>>);

impl IndexSnapshot {
    pub(super) fn read(git: &Anchor) -> Result<Self, Error> {
        Ok(Self(read(git, b"index", INDEX_LIMIT)?))
    }

    pub(super) fn confirm(&self, git: &Anchor) -> Result<(), Error> {
        if Self::read(git)?.0 != self.0 {
            return Err(WorkflowError::Conflict(b"index".to_vec()).into());
        }
        Ok(())
    }

    pub(super) fn bytes(&self) -> Option<&[u8]> {
        self.0.as_deref()
    }

    pub(super) fn decode(&self, repo: &LocalRepository) -> Result<index::Index<'_>, Error> {
        let hash = repo.hash();
        let config = repo.store.config();
        for (section, key) in [
            (b"core".as_slice(), b"splitindex".as_slice()),
            (b"core", b"sparsecheckout"),
            (b"index", b"sparse"),
            (b"feature", b"manyfiles"),
        ] {
            for config in [Some(config), repo.store.worktree_config()]
                .into_iter()
                .flatten()
            {
                if config.boolean(section, key).map_err(boxed)? == Some(true) {
                    return Err(Error::UnsupportedCapability(
                        "split, sparse or version 4 index",
                    ));
                }
                if let Some(version) = config.get(b"index", None, b"version")
                    && !matches!(version.value.as_deref(), Some(b"2" | b"3"))
                {
                    return Err(Error::UnsupportedCapability("index version"));
                }
            }
        }
        let Some(bytes) = &self.0 else {
            return Ok(index::Index {
                version: Version::V2,
                entries: Vec::new(),
                extensions: b"",
                checksum: Oid::from_bytes(hash, &[0; 32][..hash.byte_len()])?,
            });
        };
        let result = index::decode(bytes, hash)?;
        let (body, digest) = index::split_checksum(bytes, hash)?;
        index::verify_checksum(digest, checksum(hash, body)?)?;
        Ok(result)
    }
}

pub(super) fn indexed(entries: &[Entry<'_>]) -> Result<Tree, Error> {
    let mut map = BTreeMap::new();
    for entry in entries {
        if entry.stage != 0 {
            return Err(Error::UnmergedIndex);
        }
        if entry.assume_valid
            || entry.skip_worktree
            || entry.intent_to_add
            || entry.stat[6] == 0o160000
        {
            return Err(Error::UnsupportedCapability("special index entries"));
        }
        map.insert(
            entry.path.to_vec(),
            Leaf {
                mode: entry.stat[6],
                oid: entry.oid,
            },
        );
    }
    Ok(map)
}

fn checksum(hash: HashKind, bytes: &[u8]) -> Result<Oid, Error> {
    Ok(match hash {
        HashKind::Sha1 => {
            let mut digest = sha1dc::Hasher::new();
            digest.update(bytes);
            Oid::Sha1(
                *digest
                    .finalize()
                    .map_err(|_| boxed(crate::store::Error::Collision))?
                    .as_bytes(),
            )
        }
        HashKind::Sha256 => Oid::Sha256(Sha256::digest(bytes).into()),
    })
}

pub(super) fn encode_index(hash: HashKind, entries: &[Entry<'_>]) -> Result<Vec<u8>, Error> {
    let version = if entries
        .iter()
        .any(|entry| entry.skip_worktree || entry.intent_to_add)
    {
        Version::V3
    } else {
        Version::V2
    };
    let mut body = match index::encode_body(entries, version, hash) {
        Ok(body) => body,
        #[cfg(unix)]
        Err(rgit_kernel::KernelError::InvalidPath) => {
            crate::inspection::encode_native_index(entries, version)?
        }
        Err(error) => return Err(error.into()),
    };
    body.extend_from_slice(checksum(hash, &body)?.as_bytes());
    Ok(body)
}

pub(super) fn tree_index(hash: HashKind, tree: &Tree) -> Result<Vec<u8>, Error> {
    let entries = tree
        .iter()
        .map(|(path, leaf)| entry(path, *leaf))
        .collect::<Vec<_>>();
    encode_index(hash, &entries)
}

pub(super) fn entry(path: &[u8], leaf: Leaf) -> Entry<'_> {
    let mut stat = [0; 10];
    stat[6] = leaf.mode;
    Entry {
        stat,
        oid: leaf.oid,
        stage: 0,
        assume_valid: false,
        skip_worktree: false,
        intent_to_add: false,
        path,
    }
}

pub(super) fn validate_names<'a>(
    repo: &LocalRepository,
    names: impl Iterator<Item = &'a [u8]>,
) -> Result<(), Error> {
    let mut files = BTreeSet::new();
    let mut directories = BTreeSet::new();
    let mut spellings = BTreeMap::new();
    for path in names {
        validate_path(path)?;
        let fold = |path: &[u8]| match std::str::from_utf8(path) {
            Ok(text) => text.to_lowercase().into_bytes(),
            Err(_) => path.to_ascii_lowercase(),
        };
        for part in parents(path).chain(std::iter::once(path)) {
            if (repo.store.settings().ignore_case || cfg!(windows))
                && spellings
                    .insert(fold(part), part)
                    .is_some_and(|other| other != part)
            {
                return Err(WorkflowError::ChangedPath(part.to_vec()).into());
            }
            if part != path {
                directories.insert(part);
            }
        }
        files.insert(path);
    }
    if let Some(path) = files.intersection(&directories).next() {
        return Err(WorkflowError::ChangedPath(path.to_vec()).into());
    }
    Ok(())
}

struct Change {
    data: Vec<u8>,
    leaf: Leaf,
}

pub(super) struct Checkout {
    write: BTreeMap<Vec<u8>, Change>,
    remove: BTreeSet<Vec<u8>>,
    directories: BTreeSet<Vec<u8>>,
    observed: BTreeMap<Vec<u8>, Option<Meta>>,
    clean: BTreeMap<Vec<u8>, Change>,
    trust_mode: bool,
}

type CheckoutObjects<'a> = (&'a ObjectDatabase, Option<&'a BTreeMap<Oid, Vec<u8>>>);

impl Checkout {
    pub(super) fn new(
        repo: &LocalRepository,
        wt: Option<&Anchor>,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        require_clean: bool,
        db: &ObjectDatabase,
    ) -> Result<Self, Error> {
        Self::with_blobs(repo, wt, source, target, paths, require_clean, (db, None))
    }

    pub(super) fn with_blobs(
        repo: &LocalRepository,
        wt: Option<&Anchor>,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        require_clean: bool,
        objects: CheckoutObjects<'_>,
    ) -> Result<Self, Error> {
        let (db, blobs) = objects;
        let config = repo.store.config();
        let config_value = |key| {
            repo.store
                .worktree_config()
                .and_then(|config| config.get(b"core", None, key))
                .or_else(|| config.get(b"core", None, key))
        };
        if !paths.is_empty()
            && (config_value(b"attributesfile").is_some()
                || config_value(b"autocrlf").is_some_and(|entry| {
                    !entry.value.as_deref().is_some_and(|value| {
                        [b"false".as_slice(), b"no", b"off", b"0"]
                            .iter()
                            .any(|off| off.eq_ignore_ascii_case(value))
                    })
                }))
        {
            return Err(Error::UnsupportedCapability("checkout content conversion"));
        }
        let mut plan = Self {
            write: BTreeMap::new(),
            remove: BTreeSet::new(),
            directories: BTreeSet::new(),
            observed: BTreeMap::new(),
            clean: BTreeMap::new(),
            trust_mode: config
                .boolean(b"core", b"filemode")
                .map_err(boxed)?
                .unwrap_or(!cfg!(windows)),
        };
        let mut loaded = 0usize;
        check_attributes(repo, wt, target, paths, objects)?;
        for path in paths {
            if let Some(&leaf) = target.get(path) {
                if leaf.mode == 0o120000 && (cfg!(windows) || !repo.store.settings().symlinks) {
                    return Err(Error::UnsupportedCapability("checkout symbolic links"));
                }
                let change = if let Some(data) = blobs.and_then(|blobs| blobs.get(&leaf.oid)) {
                    loaded = loaded.saturating_add(data.len());
                    if loaded > DATA_LIMIT {
                        return Err(WorkflowError::Limit("checkout bytes").into());
                    }
                    Change {
                        data: data.clone(),
                        leaf,
                    }
                } else {
                    let change = content(db, leaf, &mut loaded)?;
                    repo.sync_object(leaf.oid)?;
                    change
                };
                plan.write.insert(path.clone(), change);
            }
            if let Some(&leaf) = source.get(path) {
                if !target.contains_key(path) {
                    plan.remove.insert(path.clone());
                }
                if require_clean {
                    let expected = if let Some(data) = blobs.and_then(|blobs| blobs.get(&leaf.oid))
                    {
                        Change {
                            data: data.clone(),
                            leaf,
                        }
                    } else {
                        content(db, leaf, &mut loaded)?
                    };
                    plan.clean.insert(path.clone(), expected);
                }
            }
        }
        if let Some(wt) = wt {
            plan.observe(wt, source, require_clean)?;
            plan.confirm(wt)?;
        }
        Ok(plan)
    }

    pub(super) fn require_clean_tree(
        &mut self,
        wt: &Anchor,
        source: &Tree,
        db: &ObjectDatabase,
    ) -> Result<(), Error> {
        let mut loaded = 0usize;
        for (path, &leaf) in source {
            self.clean
                .insert(path.clone(), content(db, leaf, &mut loaded)?);
        }
        self.confirm(wt)
    }

    fn observe(&mut self, wt: &Anchor, source: &Tree, require_clean: bool) -> Result<(), Error> {
        let paths = self
            .write
            .keys()
            .chain(&self.remove)
            .cloned()
            .collect::<Vec<_>>();
        for path in paths {
            let mut blocked = false;
            for parent in parents(&path) {
                let meta = observe(wt, parent)?;
                self.observed.insert(parent.to_vec(), meta);
                match meta.map(|meta| meta.kind) {
                    Some(Kind::Dir) => {
                        if wt.lstat(&join(parent, b".git"))?.is_some() {
                            return Err(Error::UnsupportedCapability(
                                "checkout into a nested repository",
                            ));
                        }
                    }
                    Some(Kind::File { .. } | Kind::Symlink)
                        if self.remove.contains(parent)
                            || (!require_clean
                                && self.remove.contains(&path)
                                && self
                                    .write
                                    .get(parent)
                                    .map(|change| {
                                        matches_content(wt, parent, change, self.trust_mode)
                                    })
                                    .transpose()?
                                    .unwrap_or(false)) =>
                    {
                        blocked = true;
                        break;
                    }
                    None => {
                        blocked = true;
                        break;
                    }
                    _ => return Err(WorkflowError::ChangedPath(parent.to_vec()).into()),
                }
            }
            if blocked {
                continue;
            }
            let meta = observe(wt, &path)?;
            self.observed.insert(path.clone(), meta);
            match meta.map(|meta| meta.kind) {
                Some(Kind::Dir)
                    if self.write.contains_key(&path)
                        && (!source.contains_key(&path) || !require_clean) =>
                {
                    self.collect_obsolete_dirs(wt, &path)?;
                }
                Some(Kind::Dir)
                    if !require_clean
                        && self.remove.contains(&path)
                        && self
                            .write
                            .keys()
                            .any(|target| super::branch::is_parent(&path, target)) => {}
                Some(Kind::File { .. } | Kind::Symlink) if source.contains_key(&path) => {}
                Some(Kind::File { .. } | Kind::Symlink)
                    if !require_clean
                        && self
                            .write
                            .get(&path)
                            .map(|change| matches_content(wt, &path, change, self.trust_mode))
                            .transpose()?
                            .unwrap_or(false) => {}
                None => {}
                _ => return Err(WorkflowError::ChangedPath(path).into()),
            }
        }
        Ok(())
    }

    fn collect_obsolete_dirs(&mut self, wt: &Anchor, start: &[u8]) -> Result<(), Error> {
        let mut pending = vec![start.to_vec()];
        while let Some(dir) = pending.pop() {
            if !self
                .remove
                .iter()
                .any(|path| super::branch::is_parent(&dir, path))
            {
                return Err(WorkflowError::ChangedPath(dir).into());
            }
            for (leaf, kind) in wt.read_dir(&dir)? {
                let path = join(&dir, &leaf);
                match kind {
                    Kind::Dir => pending.push(path),
                    Kind::File { .. } | Kind::Symlink if self.remove.contains(&path) => {}
                    _ => return Err(WorkflowError::ChangedPath(path).into()),
                }
            }
            self.observed.insert(dir.clone(), observe(wt, &dir)?);
            self.directories.insert(dir);
        }
        Ok(())
    }

    pub(super) fn confirm(&self, wt: &Anchor) -> Result<(), Error> {
        for (path, expected) in &self.observed {
            if !same_identity(*expected, observe(wt, path)?) {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
        }
        for (path, expected) in &self.clean {
            if !matches_content(wt, path, expected, self.trust_mode)? {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
        }
        Ok(())
    }

    pub(super) fn refuse_untracked_overwrites(&self, source: &Tree) -> Result<(), Error> {
        for path in self.write.keys() {
            if !source.contains_key(path)
                && self
                    .observed
                    .get(path)
                    .is_some_and(|observed| observed.is_some_and(|meta| meta.kind != Kind::Dir))
            {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
        }
        Ok(())
    }

    pub(super) fn apply(&self, wt: &Anchor, clone_from: Option<&Anchor>) -> Result<(), Error> {
        self.confirm(wt)?;
        self.apply_inner(wt, clone_from).map_err(|source| {
            WorkflowError::Interrupted {
                stage: "worktree publication began; reset --hard to the desired commit to recover",
                source,
            }
            .into()
        })
    }

    fn apply_inner(&self, wt: &Anchor, clone_from: Option<&Anchor>) -> Result<(), Error> {
        for path in &self.remove {
            if let Some(Some(expected)) = self.observed.get(path)
                && expected.kind != Kind::Dir
            {
                let (parent, leaf) = self.open_parent(wt, path, false)?;
                let parent = parent.as_ref().unwrap_or(wt);
                require_identity(parent, leaf, Some(*expected))?;
                self.confirm_leaf(path, parent, leaf)?;
                parent.unlink(leaf)?;
                parent.sync()?;
                failpoint("checkout.after-leaf")?;
            }
        }
        for path in self.directories.iter().rev() {
            let (parent, leaf) = self.open_parent(wt, path, false)?;
            let parent = parent.as_ref().unwrap_or(wt);
            require_identity(parent, leaf, self.observed[path])?;
            parent.rmdir(leaf)?;
            parent.sync()?;
        }
        let mut created = BTreeMap::new();
        for (path, change) in &self.write {
            for parent in parents(path) {
                if let Some(Some(meta)) = self.observed.get(parent)
                    && meta.kind == Kind::Dir
                {
                    require_identity(wt, parent, Some(*meta))?;
                } else if let Some(&meta) = created.get(parent) {
                    require_identity(wt, parent, Some(meta))?;
                } else {
                    if !wt.mkdir(parent)? {
                        return Err(WorkflowError::ChangedPath(parent.to_vec()).into());
                    }
                    created.insert(
                        parent.to_vec(),
                        observe(wt, parent)?
                            .ok_or_else(|| WorkflowError::ChangedPath(parent.to_vec()))?,
                    );
                    super::branch::sync_parent(wt, parent)?;
                }
            }
            let (parent, leaf) = self.open_parent(wt, path, true)?;
            let parent = parent.as_ref().unwrap_or(wt);
            let expected = self
                .observed
                .get(path)
                .copied()
                .flatten()
                .filter(|meta| meta.kind != Kind::Dir);
            require_identity(parent, leaf, expected)?;
            self.confirm_leaf(path, parent, leaf)?;
            let clone_source = clone_from.and_then(|source| clone_candidate(source, path, change));
            publish_file(parent, leaf, change, expected, clone_source.as_ref())?;
            failpoint("checkout.after-leaf")?;
        }
        Ok(())
    }

    fn confirm_leaf(&self, path: &[u8], parent: &Anchor, leaf: &[u8]) -> Result<(), Error> {
        if let Some(expected) = self.clean.get(path)
            && !matches_content(parent, leaf, expected, self.trust_mode)?
        {
            return Err(WorkflowError::ChangedPath(path.to_vec()).into());
        }
        Ok(())
    }

    fn open_parent<'a>(
        &self,
        wt: &Anchor,
        path: &'a [u8],
        allow_new: bool,
    ) -> Result<(Option<Anchor>, &'a [u8]), Error> {
        let Some(prefix) = parents(path).next_back() else {
            return Ok((None, path));
        };
        let anchor = wt.sub(prefix)?;
        if let Some(Some(expected)) = self
            .observed
            .get(prefix)
            .filter(|meta| meta.is_some_and(|m| m.kind == Kind::Dir))
        {
            if anchor.id()? != expected.id {
                return Err(WorkflowError::ChangedPath(prefix.to_vec()).into());
            }
        } else if !allow_new {
            return Err(WorkflowError::ChangedPath(prefix.to_vec()).into());
        }
        Ok((Some(anchor), &path[prefix.len() + 1..]))
    }
}

// Conversion support is deliberately bounded to repositories whose relevant
// attribute sources contain no conversion assignments. Include target-side
// attributes even when they are unchanged in the index or absent on disk.
pub(super) fn check_attributes(
    repo: &LocalRepository,
    wt: Option<&Anchor>,
    target: &Tree,
    paths: &BTreeSet<Vec<u8>>,
    (db, blobs): CheckoutObjects<'_>,
) -> Result<(), Error> {
    if paths.is_empty() {
        return Ok(());
    }
    let limit = 8 * 1024 * 1024;
    if let Some(bytes) = read(&repo.common, b"info/attributes", limit)? {
        check_attribute_bytes(&bytes, blobs.is_some())?;
    }
    let mut dirs = BTreeSet::from([b"".as_slice()]);
    dirs.extend(paths.iter().flat_map(|path| parents(path)));
    for dir in dirs {
        let name = join(dir, b".gitattributes");
        if let Some(leaf) = target.get(&name) {
            if leaf.mode == 0o120000 {
                return Err(Error::UnsupportedCapability("symbolic link attributes"));
            }
            let data = match blobs.and_then(|blobs| blobs.get(&leaf.oid)) {
                Some(data) => data.clone(),
                None => content(db, *leaf, &mut 0)?.data,
            };
            if data.len() > limit {
                return Err(WorkflowError::Limit("attributes").into());
            }
            check_attribute_bytes(&data, blobs.is_some())?;
        }
        if let Some(wt) = wt {
            let mut complete = true;
            for part in parents(&name) {
                if wt.lstat(part)?.is_none_or(|meta| meta.kind != Kind::Dir) {
                    complete = false;
                    break;
                }
            }
            if complete && let Some(bytes) = read(wt, &name, limit)? {
                check_attribute_bytes(&bytes, blobs.is_some())?;
            }
        }
    }
    Ok(())
}

fn check_attribute_bytes(bytes: &[u8], merging: bool) -> Result<(), Error> {
    for line in bytes.split(|&byte| byte == b'\n') {
        if line.trim_ascii_start().starts_with(b"#") {
            continue;
        }
        if line
            .split(|byte: &u8| byte.is_ascii_whitespace() || *byte == b'"')
            .any(|part| {
                let name = part.split(|&b| b == b'=').next().unwrap_or_default();
                (merging && matches!(name, b"merge" | b"conflict-marker-size"))
                    || matches!(
                        name,
                        b"filter"
                            | b"working-tree-encoding"
                            | b"text"
                            | b"eol"
                            | b"crlf"
                            | b"ident"
                    )
            })
        {
            return Err(Error::UnsupportedCapability("checkout content conversion"));
        }
    }
    Ok(())
}

fn content(db: &ObjectDatabase, leaf: Leaf, loaded: &mut usize) -> Result<Change, Error> {
    let object = db.read(leaf.oid).map_err(boxed)?;
    if object.kind != ObjectKind::Blob {
        return Err(WorkflowError::Malformed("checkout blob type").into());
    }
    if leaf.mode == 0o120000
        && (object.data.is_empty() || object.data.contains(&0) || object.data.len() > 1023)
    {
        return Err(Error::UnsupportedCapability("symbolic link payload"));
    }
    *loaded = loaded.saturating_add(object.data.len());
    if *loaded > DATA_LIMIT {
        return Err(WorkflowError::Limit("checkout payloads").into());
    }
    Ok(Change {
        data: object.data,
        leaf,
    })
}

fn observe(wt: &Anchor, path: &[u8]) -> Result<Option<Meta>, Error> {
    wt.lstat(path)
}

pub(super) fn same_identity(a: Option<Meta>, b: Option<Meta>) -> bool {
    a.map(|m| (m.id, m.kind)) == b.map(|m| (m.id, m.kind))
}

pub(super) fn require_identity(
    wt: &Anchor,
    path: &[u8],
    expected: Option<Meta>,
) -> Result<(), Error> {
    if !same_identity(expected, observe(wt, path)?) {
        return Err(WorkflowError::ChangedPath(path.to_vec()).into());
    }
    Ok(())
}

pub(super) fn check_content(
    wt: &Anchor,
    path: &[u8],
    leaf: Leaf,
    db: &ObjectDatabase,
    trust_mode: bool,
) -> Result<bool, Error> {
    matches_content(wt, path, &content(db, leaf, &mut 0)?, trust_mode)
}

fn matches_content(
    wt: &Anchor,
    path: &[u8],
    expected: &Change,
    trust_mode: bool,
) -> Result<bool, Error> {
    let Some(meta) = observe(wt, path)? else {
        return Ok(false);
    };
    match meta.kind {
        Kind::Symlink if expected.leaf.mode == 0o120000 => Ok(wt.read_link(path)? == expected.data),
        Kind::File { executable }
            if expected.leaf.mode != 0o120000
                && (!trust_mode || executable == (expected.leaf.mode == 0o100755))
                && meta.len == expected.data.len() as u64 =>
        {
            let (file, opened) = wt.open_read(path)?;
            if opened.id != meta.id {
                return Ok(false);
            }
            file_matches(file, &expected.data)
        }
        _ => Ok(false),
    }
}

fn file_matches(file: File, expected: &[u8]) -> Result<bool, Error> {
    let mut bytes = Vec::new();
    file.take(expected.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes == expected)
}

fn clone_candidate(source: &Anchor, path: &[u8], change: &Change) -> Option<File> {
    if change.leaf.mode == 0o120000 {
        return None;
    }
    let (file, meta) = source.open_read(path).ok()?;
    if meta.kind
        != (Kind::File {
            executable: change.leaf.mode == 0o100755,
        })
        || meta.len != change.data.len() as u64
        || !file_matches(file.try_clone().ok()?, &change.data).ok()?
    {
        return None;
    }
    Some(file)
}

fn publish_file(
    parent: &Anchor,
    leaf: &[u8],
    change: &Change,
    expected: Option<Meta>,
    clone_source: Option<&File>,
) -> Result<(), Error> {
    let temp = format!(".rgit-checkout-{}", unique_suffix());
    let temp = temp.as_bytes();
    if change.leaf.mode == 0o120000 {
        parent.symlink(&change.data, temp)?;
    } else {
        write_file(parent, temp, change, clone_source)?;
    }
    let result = (|| {
        require_identity(parent, leaf, expected)?;
        if expected.is_some() {
            parent.replace_worktree(temp, leaf)?;
        } else {
            parent.rename_noreplace(temp, leaf)?;
        }
        parent.sync()
    })();
    if result.is_err() {
        let _ = parent.unlink(temp);
    }
    result
}

fn write_file(
    parent: &Anchor,
    name: &[u8],
    change: &Change,
    source: Option<&File>,
) -> Result<(), Error> {
    #[cfg(target_os = "macos")]
    if let Some(source) = source
        && parent.try_clone_new_file(source, name)?
    {
        let result = (|| {
            let (file, _) = parent.open_read(name)?;
            if file_matches(file.try_clone()?, &change.data)? {
                file.sync_all()?;
                return Ok(true);
            }
            Ok::<_, Error>(false)
        })();
        if matches!(result, Ok(true)) {
            return Ok(());
        }
        parent.unlink(name)?;
        result?;
    }
    let mode = if change.leaf.mode == 0o100755 {
        0o777
    } else {
        0o666
    };
    let mut file = parent.create_new(name, mode)?;
    let result = (|| {
        #[cfg(all(
            target_os = "linux",
            not(any(target_arch = "sparc", target_arch = "sparc64"))
        ))]
        if let Some(source) = source
            && crate::fsx::try_clone_file_data(source, &file)?
        {
            if file_matches(parent.open_read(name)?.0, &change.data)? {
                return Ok(file.sync_all()?);
            }
            file.set_len(0)?;
        }
        let _ = source;
        file.write_all(&change.data)?;
        Ok(file.sync_all()?)
    })();
    if result.is_err() {
        drop(file);
        let _ = parent.unlink(name);
    }
    result
}
