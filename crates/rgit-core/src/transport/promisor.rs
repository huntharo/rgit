//! Partial transfer policy, configuration and exact-object retrieval.
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::BTreeSet,
    rc::Rc,
};

use rgit_kernel::oid::{ObjectKind, Oid};

use crate::{
    ObjectId, Repository,
    rev_list::ObjectFilter,
    store::{
        self,
        config::{Config, boolean},
    },
    write::{
        LockFile,
        config::{assignment, header},
    },
};

use super::{
    Error, Options, approve, configuration,
    local::{FetchRequest, Peer},
    quarantine::{Quarantine, Validation, preflight},
    shallow::Depth,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Filter {
    BlobNone,
    TreeZero,
    BlobLimit(u64),
    Extended(Box<ExtendedFilter>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExtendedFilter {
    spec: Vec<u8>,
    tree_depth: Option<u64>,
    blob_limit: Option<u64>,
    sparse: Option<Vec<u8>>,
}

impl ExtendedFilter {
    fn add(&mut self, filter: ObjectFilter) -> Result<(), Error> {
        match filter {
            ObjectFilter::BlobNone => self.blob_limit = Some(0),
            ObjectFilter::BlobLimit(limit) => {
                self.blob_limit = Some(self.blob_limit.map_or(limit, |old| old.min(limit)));
            }
            ObjectFilter::TreeDepth(depth) => {
                self.tree_depth = Some(self.tree_depth.map_or(depth, |old| old.min(depth)));
            }
            ObjectFilter::SparseOid(spec)
                if self.sparse.is_none()
                    && !spec.is_empty()
                    && !spec.iter().any(|byte| byte.is_ascii_control()) =>
            {
                self.sparse = Some(spec);
            }
            ObjectFilter::Combine(filters) => {
                for filter in filters {
                    self.add(filter)?;
                }
            }
            ObjectFilter::SparseOid(_) => {
                return Err(Error::InvalidFilter);
            }
        }
        Ok(())
    }
}

impl Filter {
    pub(crate) fn parse(input: &[u8]) -> Result<Self, Error> {
        if !input.starts_with(b"combine:") && !input.starts_with(b"sparse:oid=") {
            return Self::parse_simple(input);
        }
        // Include pkt-line framing, the argument name, and the final LF.
        if input.len() > rgit_kernel::pktline::MAX_PACKET - 12
            || input.iter().any(|byte| byte.is_ascii_control())
        {
            return Err(Error::InvalidFilter);
        }
        let mut extended = ExtendedFilter {
            spec: input.to_vec(),
            tree_depth: None,
            blob_limit: None,
            sparse: None,
        };
        extended.add(ObjectFilter::parse_nested(input, 0).map_err(|_| Error::InvalidFilter)?)?;
        Ok(Self::Extended(Box::new(extended)))
    }

    pub(crate) fn parse_simple(input: &[u8]) -> Result<Self, Error> {
        match input {
            b"blob:none" => Ok(Self::BlobNone),
            b"tree:0" => Ok(Self::TreeZero),
            _ => {
                // The transport grammar requires an unsigned decimal
                // prefix even though u64::from_str accepts a leading '+'.
                if !input
                    .strip_prefix(b"blob:limit=")
                    .and_then(|n| n.first())
                    .is_some_and(u8::is_ascii_digit)
                {
                    return Err(Error::InvalidFilter);
                }
                let Ok(ObjectFilter::BlobLimit(limit)) = ObjectFilter::parse_nested(input, 0)
                else {
                    return Err(Error::InvalidFilter);
                };
                Ok(Self::BlobLimit(limit))
            }
        }
    }

    fn blob_limit(&self) -> Option<u64> {
        match self {
            Self::BlobNone | Self::TreeZero => Some(0),
            Self::BlobLimit(limit) => Some(*limit),
            Self::Extended(filter) if filter.tree_depth == Some(0) => Some(0),
            Self::Extended(filter) => filter.blob_limit,
        }
    }

    pub(super) fn tree_depth(&self) -> Option<u64> {
        match self {
            Self::TreeZero => Some(0),
            Self::Extended(filter) => filter.tree_depth,
            Self::BlobNone | Self::BlobLimit(_) => None,
        }
    }

    fn sparse(&self) -> Option<&[u8]> {
        match self {
            Self::Extended(filter) => filter.sparse.as_deref(),
            Self::BlobNone | Self::TreeZero | Self::BlobLimit(_) => None,
        }
    }

    pub(super) fn sparse_rules(
        &self,
        repo: &Repository,
    ) -> Result<Option<crate::write::SparseFilterRules>, Error> {
        self.sparse()
            .map(|spec| crate::rev_list::load_sparse_rules(repo, spec))
            .transpose()
            .map_err(|error| Error::InvalidSparseFilter(Box::new(error)))
    }

    pub(super) fn omits_without_size(&self, kind: ObjectKind) -> bool {
        match kind {
            ObjectKind::Tree => self.tree_depth() == Some(0),
            ObjectKind::Blob => self.blob_limit() == Some(0),
            ObjectKind::Commit | ObjectKind::Tag => false,
        }
    }

    pub(crate) fn may_omit(&self, kind: ObjectKind) -> bool {
        match kind {
            ObjectKind::Tree => self.tree_depth().is_some(),
            ObjectKind::Blob => {
                self.blob_limit().is_some()
                    || self.sparse().is_some()
                    || self.tree_depth().is_some()
            }
            ObjectKind::Commit | ObjectKind::Tag => false,
        }
    }

    pub(crate) fn omits(&self, kind: ObjectKind, len: usize) -> bool {
        self.omits_without_size(kind)
            || kind == ObjectKind::Blob
                && self.blob_limit().is_some_and(|limit| len as u64 >= limit)
    }

    pub(super) fn spec(&self) -> Cow<'_, [u8]> {
        match self {
            Self::BlobNone => Cow::Borrowed(b"blob:none"),
            Self::TreeZero => Cow::Borrowed(b"tree:0"),
            Self::BlobLimit(limit) => Cow::Owned(format!("blob:limit={limit}").into_bytes()),
            Self::Extended(filter) => Cow::Borrowed(&filter.spec),
        }
    }
}

impl std::fmt::Display for Filter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&String::from_utf8_lossy(&self.spec()))
    }
}

pub(crate) fn configured(repo: &store::Repository) -> bool {
    repo.config()
        .get(b"extensions", None, b"partialclone")
        .is_some()
        || std::iter::once(repo.config())
            .chain(repo.worktree_config())
            .flat_map(Config::entries)
            .any(|entry| {
                entry.section.as_ref() == b"remote"
                    && entry.subsection.is_some()
                    && entry.name == b"promisor"
                    && !matches!(boolean(entry), Ok(false))
            })
}

pub(super) fn remote_filter(repo: &Repository, remote: &[u8]) -> Result<Option<Filter>, Error> {
    configuration(repo)
        .filter(|entry| {
            entry.section.as_ref() == b"remote"
                && entry.subsection.as_deref() == Some(remote)
                && entry.name == b"partialclonefilter"
        })
        .last()
        .map(|entry| Filter::parse(entry.value.as_deref().unwrap_or_default()))
        .transpose()
}

pub(super) fn install_config(
    repo: &Repository,
    remote: &[u8],
    filter: &Filter,
) -> Result<(), Error> {
    let current = repo.inner.config();
    let filter = filter.spec();
    let mut edits = Vec::new();
    let mut add = Vec::new();
    let mut set =
        |section: &[u8], sub: Option<&[u8]>, key: &[u8], value: &[u8]| -> Result<(), Error> {
            let replacement = assignment(key, value)?;
            if let Some(entry) = current.get(section, sub, key) {
                if entry.value.as_deref() != Some(value) {
                    let index = current
                        .entries()
                        .iter()
                        .position(|item| std::ptr::eq(item, entry))
                        .ok_or(Error::Protocol("inconsistent config snapshot"))?;
                    edits.push((current.variables[index].clone(), replacement));
                }
            } else {
                add.extend(header(section, sub)?);
                add.extend_from_slice(b"\n\t");
                add.extend(replacement);
                add.push(b'\n');
            }
            Ok(())
        };
    set(b"core", None, b"repositoryformatversion", b"1")?;
    if current.get(b"extensions", None, b"partialclone").is_none() {
        set(b"extensions", None, b"partialclone", remote)?;
    }
    set(b"remote", Some(remote), b"promisor", b"true")?;
    set(b"remote", Some(remote), b"partialclonefilter", &filter)?;
    let common = repo.inner.shared();
    let mut lock = LockFile::acquire_at(common, b"config", crate::fsx::FsyncComponent::Reference)?;
    let disk = store::read_optional(common, b"config", store::METADATA_LIMIT)?;
    if edits.is_empty() && add.is_empty() && disk.as_deref() == Some(current.raw()) {
        lock.confirm_ownership()?;
        return Ok(());
    }
    edits.sort_by_key(|(range, _)| range.start);
    let mut bytes = Vec::new();
    let mut offset = 0;
    for (range, replacement) in edits {
        bytes.extend_from_slice(&current.raw()[offset..range.start]);
        bytes.extend(replacement);
        offset = range.end;
    }
    bytes.extend_from_slice(&current.raw()[offset..]);
    if !add.is_empty() {
        bytes.push(b'\n');
        bytes.extend(add);
    }
    if bytes.len() > store::METADATA_LIMIT {
        return Err(store::Error::Limit("repository config").into());
    }
    Config::parse(bytes.clone())?.format(true)?;
    if disk.as_deref() == Some(&bytes) {
        return Ok(());
    }
    if disk.as_deref() != Some(current.raw()) {
        return Err(Error::Protocol(
            "repository config changed during partial fetch",
        ));
    }
    lock.write_all(&bytes)?;
    lock.commit()?;
    Ok(())
}

type OptionsProvider = Rc<dyn Fn() -> Result<Options, Error>>;

thread_local! {
    static OPTIONS: RefCell<Option<OptionsProvider>> = RefCell::new(None);
    static FETCHING: Cell<bool> = const { Cell::new(false) };
}

/// Provide caller-owned credentials and an optional SSH runner to lazy reads
/// made on this thread during the operation. Nested scopes restore the parent.
pub fn with_promisor_options<T>(
    options: impl Fn() -> Result<Options, Error> + 'static,
    operation: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<OptionsProvider>);
    impl Drop for Restore {
        fn drop(&mut self) {
            OPTIONS.with(|options| options.replace(self.0.take()));
        }
    }
    let _restore = Restore(OPTIONS.with(|slot| slot.replace(Some(Rc::new(options)))));
    operation()
}

impl Repository {
    /// Use the ordinary missing-object walk and bounded promisor batches.
    /// This leaves the index, worktree and advertised names unchanged.
    pub fn backfill(
        &self,
        revision: &crate::BStr,
        no_sparse: bool,
        options: &Options,
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        if !no_sparse && self.config_bool("core.sparsecheckout")?.unwrap_or(false) {
            return Err(Error::Protocol("sparse backfill requires --no-sparse"));
        }
        let walk = crate::rev_list::RevListOptions {
            objects: true,
            missing: crate::rev_list::MissingAction::Print,
            ..Default::default()
        };
        let result = self.rev_list(&[revision], &walk, crate::GraphLimits::default())?;
        let missing = result
            .missing
            .into_iter()
            .map(crate::ObjectId::oid)
            .collect();
        fetch_missing_with(&self.inner, missing, Some(options))?;
        Ok(())
    }
}

pub(crate) fn fetch_missing(
    repo: &store::Repository,
    missing: BTreeSet<Oid>,
) -> Result<(), store::Error> {
    fetch_missing_with(repo, missing, None)
}

pub(super) fn fetch_missing_with(
    repo: &store::Repository,
    missing: BTreeSet<Oid>,
    options: Option<&Options>,
) -> Result<(), store::Error> {
    let Some(&first) = missing.first() else {
        return Ok(());
    };
    let result = FETCHING.with(|fetching| {
        if fetching.replace(true) {
            return Err(Error::Protocol("recursive promisor fetch"));
        }
        struct Reset<'a>(&'a Cell<bool>);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let _reset = Reset(fetching);
        if crate::environment::var_os("GIT_NO_LAZY_FETCH")
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        {
            return Err(Error::Protocol(
                "promisor lazy fetch is disabled by GIT_NO_LAZY_FETCH",
            ));
        }
        let repo = Repository {
            inner: repo.clone(),
        };
        if let Some(options) = options {
            return fetch_from_remotes(&repo, missing, options);
        }
        let provider = OPTIONS.with(|slot| slot.borrow().clone());
        let options = match provider {
            Some(provider) => provider()?,
            None => Options::default(),
        };
        fetch_from_remotes(&repo, missing, &options)
    });
    result.map_err(|error| store::Error::Promisor(first, Box::new(error)))
}

fn fetch_from_remotes(
    repo: &Repository,
    missing: BTreeSet<Oid>,
    options: &Options,
) -> Result<(), Error> {
    let default = repo
        .inner
        .config()
        .get(b"extensions", None, b"partialclone")
        .and_then(|entry| entry.value.as_deref());
    let mut flags = std::collections::BTreeMap::new();
    let mut urls = BTreeSet::new();
    for entry in configuration(repo) {
        if entry.section.as_ref() == b"remote"
            && let Some(name) = entry.subsection.as_deref()
        {
            match entry.name.as_slice() {
                b"promisor" => {
                    flags.insert(name, entry);
                }
                b"url" => {
                    urls.insert(name);
                }
                _ => {}
            }
        }
    }
    let mut remotes = Vec::new();
    for (name, entry) in flags {
        if Some(name) != default && urls.contains(name) && boolean(entry)? {
            remotes.push(name);
        }
    }
    remotes.extend(default.filter(|name| urls.contains(name)));
    if remotes.is_empty() {
        return Err(Error::PromisorUnavailable);
    }
    let db = repo.inner.local_object_database()?;
    let mut reader = store::odb::ReadSession::new(&db);
    let mut ids = missing.into_iter().peekable();
    while ids.peek().is_some() {
        let mut batches = vec![ids.by_ref().take(4096).collect::<BTreeSet<_>>()];
        while let Some(mut batch) = batches.pop() {
            let mut failure = None;
            for remote in &remotes {
                options.cancellation.check()?;
                match retrieve(repo, remote, &batch, options, &Filter::TreeZero) {
                    Ok(()) => {
                        batch.clear();
                        break;
                    }
                    Err(error) => failure = Some(error),
                }
                // A candidate can have installed objects in a successful prefix.
                for id in std::mem::take(&mut batch) {
                    if !reader.contains_local(id)? {
                        batch.insert(id);
                    }
                }
                if batch.is_empty() {
                    break;
                }
            }
            if batch.is_empty() {
                continue;
            }
            if batch.len() == 1 || remotes.len() == 1 {
                return Err(failure.unwrap_or(Error::PromisorUnavailable));
            }
            // Some servers reject the entire request if one want is absent.
            // Split only failed requests, down to individual wants if needed.
            let middle = batch
                .iter()
                .nth(batch.len() / 2)
                .copied()
                .ok_or(Error::PromisorUnavailable)?;
            batches.push(batch.split_off(&middle));
            batches.push(batch);
        }
    }
    Ok(())
}

/// Materialize the initial checkout using the clone's explicit transport
/// options. Normal reads use the scoped caller options when needed.
pub(super) fn prepare_checkout(
    repo: &Repository,
    tip: ObjectId,
    origin: &[u8],
    root_only: bool,
    options: &Options,
) -> Result<(), Error> {
    let db = repo.inner.local_object_database()?;
    let mut reader = store::odb::ReadSession::new(&db);
    let root = reader.read(tip.oid())?;
    let mut trees = Vec::new();
    let mut missing = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let tree = super::quarantine::links(repo.object_hash(), &root)?
        .into_iter()
        .find_map(|(id, kind)| (kind == ObjectKind::Tree).then_some(id))
        .ok_or(Error::Protocol("checkout commit has no tree"))?;
    let root_tree = tree;
    trees.push(tree);
    let mut links = 0;
    while let Some(id) = trees.pop() {
        options.cancellation.check()?;
        if !seen.insert(id) {
            continue;
        }
        let tree = match reader.read(id) {
            Err(store::Error::MissingObject(missing)) if missing == id => {
                retrieve(
                    repo,
                    origin,
                    &BTreeSet::from([id]),
                    options,
                    &Filter::BlobNone,
                )?;
                reader = store::odb::ReadSession::new(&db);
                reader.read(id)?
            }
            result => result?,
        };
        if seen.len() > store::pack::MAX_PACK_OBJECTS || tree.kind != ObjectKind::Tree {
            return Err(Error::Protocol("invalid or excessive checkout trees"));
        }
        let edges = super::quarantine::links(repo.object_hash(), &tree)?;
        links += edges.len();
        if links > super::push::MAX_TRANSFER_EDGES {
            return Err(Error::Protocol("checkout exceeds object link limit"));
        }
        // A full sparse index still needs all trees, but nested blobs
        // must remain promised until the cone expands.
        let include_blobs = !root_only || id == root_tree;
        for (id, kind) in edges {
            if kind == ObjectKind::Tree {
                trees.push(id);
            } else if include_blobs && !reader.contains_local(id)? {
                missing.insert(id);
                if missing.len() > store::pack::MAX_PACK_OBJECTS {
                    return Err(Error::Protocol("checkout exceeds missing object limit"));
                }
            }
        }
    }
    if !missing.is_empty() {
        retrieve(repo, origin, &missing, options, &Filter::BlobNone)?;
    }
    Ok(())
}

fn retrieve(
    repo: &Repository,
    name: &[u8],
    missing: &BTreeSet<Oid>,
    options: &Options,
    requested: &Filter,
) -> Result<(), Error> {
    let _fsync = repo.enter_fsync_policy()?;
    let super::Approved {
        url, executable, ..
    } = approve(Some(repo), name, super::SshService::Upload, options)?;
    let root = preflight(repo)?;
    let mut peer = Peer::open(&url, executable, options, Some(repo))?;
    let cancel = peer.cancel();
    let destination = repo.inner.local_object_database()?;
    // Bound the pkt-line request even when the caller batches a large checkout.
    let mut ids = missing.iter().copied().peekable();
    // Explicit wants survive tree:0. A point lookup needs just the
    // requested tree, while initial checkout needs the tree closure.
    let mut filter = Some(requested);
    while ids.peek().is_some() {
        let wants = ids.by_ref().take(4096).collect();
        let quarantine = Quarantine::new(&root)?;
        let mut file = quarantine.create_pack()?;
        let empty = BTreeSet::new();
        let mut request = FetchRequest {
            named: &[],
            hash: repo.object_hash(),
            wants: &wants,
            previous: &empty,
            depth: Depth::Keep,
            filter,
            haves: &empty,
        };
        let fetched = match peer.fetch(&request, &[], &mut file) {
            // A server may have disabled filter advertisement since clone.
            Err(Error::FilterUnsupported) => {
                filter = None;
                request.filter = None;
                peer.fetch(&request, &[], &mut file)?
            }
            result => result?,
        };
        if !fetched.boundaries.is_empty() {
            return Err(Error::Protocol(
                "promisor object fetch returned shallow boundaries",
            ));
        }
        crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
        drop(file);
        let (pack, _) = quarantine.verify(
            repo.object_hash(),
            Validation {
                required: &[],
                optional: &[],
                boundaries: &empty,
                previous: &empty,
                destination: Some(&destination),
                filter,
                follow_seed_tags: false,
                common_tips: None,
                wants: &wants,
                ancestry: None,
            },
            cancel,
        )?;
        cancel.check()?;
        let mut reader = store::odb::ReadSession::new(&destination);
        for (oid, object) in pack.objects {
            cancel.check()?;
            if !reader.contains_local(oid)? {
                crate::write::object::materialize_verified(
                    repo.inner.shared(),
                    &root,
                    oid.into(),
                    object.kind.into(),
                    &object.data,
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_promisor_configuration_still_checks_the_locked_preimage() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let repo = crate::write::init(dir.path(), &crate::write::InitOptions::default())?;
        install_config(&repo, b"origin", &Filter::BlobNone)?;
        let stale = Repository::discover(dir.path())?;
        let local = crate::write::LocalRepository::discover(dir.path())?;
        local.config_unset(b"remote.origin.promisor", false)?;
        assert!(matches!(
            install_config(&stale, b"origin", &Filter::BlobNone),
            Err(Error::Protocol(
                "repository config changed during partial fetch"
            ))
        ));
        assert!(local.config_get(b"remote.origin.promisor")?.is_empty());
        Ok(())
    }
}
