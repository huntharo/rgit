//! Preflight and apply index and worktree transitions through held anchors.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Write},
};

use crate::inspection::{IndexState, StoredEntry, validate_path};

use rgit_kernel::{
    index::{self, Entry, Version},
    oid::{HashKind, ObjectKind, Oid},
    tree::{self, TreeMode},
};

use crate::{
    Error,
    fsx::{Anchor, Kind, Meta},
    store::odb::ObjectDatabase,
};

use super::{
    branch::{
        LocalRepository, WorkflowError, boxed, headers, join, missing, parents, parse_oid, read,
        read_commit,
    },
    failpoint,
    object::unique_suffix,
};

const INDEX_LIMIT: usize = 128 * 1024 * 1024;
const DATA_LIMIT: usize = 512 * 1024 * 1024;

impl LocalRepository {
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

pub(super) struct IndexSnapshot {
    bytes: Option<Vec<u8>>,
    modified: std::time::SystemTime,
}

impl IndexSnapshot {
    pub(super) fn read(git: &Anchor) -> Result<Self, Error> {
        let (file, meta) = match git.open_read(b"index") {
            Ok(opened) => opened,
            Err(error) if missing(&error) => {
                return Ok(Self {
                    bytes: None,
                    modified: std::time::UNIX_EPOCH,
                });
            }
            Err(error) => return Err(error),
        };
        if meta.len > INDEX_LIMIT as u64 {
            return Err(WorkflowError::Limit("repository metadata").into());
        }
        let modified = file.metadata()?.modified()?;
        let mut bytes = Vec::new();
        file.take(INDEX_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > INDEX_LIMIT {
            return Err(WorkflowError::Limit("repository metadata").into());
        }
        Ok(Self {
            bytes: Some(bytes),
            modified,
        })
    }

    pub(super) fn confirm(&self, git: &Anchor) -> Result<(), Error> {
        if Self::read(git)?.bytes != self.bytes {
            return Err(WorkflowError::Conflict(b"index".to_vec()).into());
        }
        Ok(())
    }

    pub(super) fn bytes(&self) -> Option<&[u8]> {
        self.bytes.as_deref()
    }

    pub(super) fn modified(&self) -> std::time::SystemTime {
        self.modified
    }

    pub(super) fn decode(&self, repo: &LocalRepository) -> Result<IndexState, Error> {
        for (section, key) in [
            (b"core".as_slice(), b"splitindex".as_slice()),
            (b"core", b"sparsecheckout"),
            (b"index", b"sparse"),
        ] {
            for config in [Some(repo.store.config()), repo.store.worktree_config()]
                .into_iter()
                .flatten()
            {
                if config.boolean(section, key).map_err(boxed)? == Some(true) {
                    return Err(Error::UnsupportedCapability("split or sparse index"));
                }
            }
        }
        let modified = self.modified;
        let hash = repo.hash();
        let mut index = match self.bytes() {
            Some(bytes) => crate::inspection::decode_index(bytes, hash, modified)?,
            None => IndexState {
                version: 2,
                hash,
                entries: Vec::new(),
                modified,
            },
        };
        index.version = repo.index_version(self.bytes())?;
        Ok(index)
    }
}

impl LocalRepository {
    pub(super) fn index_version(&self, current: Option<&[u8]>) -> Result<u8, Error> {
        let mut version = None;
        let mut many_files = None;
        for config in [self.store.worktree_config(), Some(self.store.config())]
            .into_iter()
            .flatten()
        {
            if version.is_none() {
                version = config
                    .get(b"index", None, b"version")
                    .map(|entry| entry.value.as_deref().unwrap_or_default());
            }
            if many_files.is_none() {
                many_files = config.boolean(b"feature", b"manyfiles").map_err(boxed)?;
            }
        }
        super::index::index_write_version(version, many_files == Some(true), current)
    }
}

pub(super) fn indexed(entries: &[StoredEntry]) -> Result<Tree, Error> {
    let mut map = BTreeMap::new();
    for entry in entries {
        if entry.stage != 0 {
            return Err(Error::UnmergedIndex);
        }
        if entry.assume_valid
            || entry.skip_worktree
            || entry.intent_to_add
            || entry.mode == 0o160000
        {
            return Err(Error::UnsupportedCapability("special index entries"));
        }
        map.insert(
            entry.path.to_vec(),
            Leaf {
                mode: entry.mode,
                oid: entry.id.oid(),
            },
        );
    }
    Ok(map)
}

pub(super) fn encode_index(
    hash: HashKind,
    requested: u8,
    entries: &[Entry<'_>],
) -> Result<Vec<u8>, Error> {
    let mut body = if requested == 4 {
        crate::inspection::encode_native_index(entries, requested, hash)?
    } else {
        let extended = entries
            .iter()
            .any(|entry| entry.skip_worktree || entry.intent_to_add);
        let version = if requested == 3 || extended {
            Version::V3
        } else {
            Version::V2
        };
        match index::encode_body(entries, version, hash) {
            Ok(body) => body,
            #[cfg(unix)]
            Err(rgit_kernel::KernelError::InvalidPath) => crate::inspection::encode_native_index(
                entries,
                if version == Version::V3 { 3 } else { 2 },
                hash,
            )?,
            Err(error) => return Err(error.into()),
        }
    };
    body.extend_from_slice(crate::inspection::hash_bytes(hash, &body)?.as_slice());
    Ok(body)
}

pub(super) fn tree_index(
    repo: &LocalRepository,
    current: Option<&[u8]>,
    tree: &Tree,
) -> Result<Vec<u8>, Error> {
    let entries = tree
        .iter()
        .map(|(path, leaf)| entry(path, *leaf))
        .collect::<Vec<_>>();
    encode_index(repo.hash(), repo.index_version(current)?, &entries)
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
        Self::plan(
            repo,
            wt,
            source,
            target,
            paths,
            require_clean,
            objects,
            None,
        )
    }

    pub(super) fn recover(
        repo: &LocalRepository,
        wt: &Anchor,
        source: &Tree,
        target: &Tree,
        before: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        db: &ObjectDatabase,
    ) -> Result<Self, Error> {
        Self::plan(
            repo,
            Some(wt),
            source,
            target,
            paths,
            true,
            (db, None),
            Some(before),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn plan(
        repo: &LocalRepository,
        wt: Option<&Anchor>,
        source: &Tree,
        target: &Tree,
        paths: &BTreeSet<Vec<u8>>,
        require_clean: bool,
        objects: CheckoutObjects<'_>,
        before_recovery: Option<&Tree>,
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
        if (cfg!(windows) || !repo.store.settings().symlinks)
            && paths
                .iter()
                .any(|path| target.get(path).is_some_and(|leaf| leaf.mode == 0o120000))
        {
            return Err(Error::UnsupportedCapability("checkout symbolic links"));
        }
        check_attributes(repo, wt, target, paths, objects)?;
        db.prefetch(paths.iter().flat_map(|path| {
            [
                target.get(path),
                require_clean.then(|| source.get(path)).flatten(),
            ]
            .into_iter()
            .flatten()
            .filter(|leaf| blobs.is_none_or(|blobs| !blobs.contains_key(&leaf.oid)))
            .map(|leaf| leaf.oid)
        }))
        .map_err(super::branch::boxed)?;
        let mut loaded = 0usize;
        for path in paths {
            if let Some(&leaf) = target.get(path) {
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
        if let Some(before) = before_recovery {
            plan.remove.extend(
                paths
                    .iter()
                    .filter(|path| before.contains_key(*path) && !target.contains_key(*path))
                    .cloned(),
            );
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
                            || (self.remove.contains(&path)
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
                    if self.remove.contains(&path)
                        && (self
                            .write
                            .keys()
                            .any(|target| super::branch::is_parent(&path, target))
                            || source
                                .keys()
                                .any(|target| super::branch::is_parent(&path, target))) => {}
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
            if !self.was_missing(path) && !matches_content(wt, path, expected, self.trust_mode)? {
                return Err(WorkflowError::ChangedPath(path.clone()).into());
            }
        }
        Ok(())
    }

    fn was_missing(&self, path: &[u8]) -> bool {
        self.observed
            .get(path)
            .is_some_and(|observed| observed.is_none())
            || parents(path).any(|parent| {
                self.observed
                    .get(parent)
                    .is_some_and(|observed| observed.is_none())
            })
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
            failpoint("checkout.before-leaf")?;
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
            publish_file(parent, leaf, change, expected, clone_source.as_ref(), None)?;
            failpoint("checkout.after-leaf")?;
        }
        Ok(())
    }

    fn confirm_leaf(&self, path: &[u8], parent: &Anchor, leaf: &[u8]) -> Result<(), Error> {
        if let Some(expected) = self.clean.get(path)
            && !self.was_missing(path)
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

pub(super) fn replace_regular(
    wt: &Anchor,
    path: &[u8],
    observed: Meta,
    previous: &[u8],
    replacement: (Vec<u8>, Oid),
) -> Result<(), Error> {
    let Kind::File { executable } = observed.kind else {
        return Err(WorkflowError::ChangedPath(path.to_vec()).into());
    };
    let (parent, leaf) = match path.iter().rposition(|&byte| byte == b'/') {
        Some(slash) => (wt.sub(&path[..slash])?, &path[slash + 1..]),
        None => (wt.clone(), path),
    };
    let (data, oid) = replacement;
    let mode = if executable { 0o100755 } else { 0o100644 };
    publish_file(
        &parent,
        leaf,
        &Change {
            data,
            leaf: Leaf { mode, oid },
        },
        Some(observed),
        None,
        Some(previous),
    )
}

fn publish_file(
    parent: &Anchor,
    leaf: &[u8],
    change: &Change,
    expected: Option<Meta>,
    clone_source: Option<&File>,
    previous: Option<&[u8]>,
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
        if let Some(previous) = previous {
            if !file_matches(parent.open_read(leaf)?.0, previous)? {
                return Err(WorkflowError::ChangedPath(leaf.to_vec()).into());
            }
            require_identity(parent, leaf, expected)?;
        }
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
