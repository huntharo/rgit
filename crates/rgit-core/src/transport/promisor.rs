//! Partial transfer policy, configuration and exact-object retrieval.
use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    fmt,
    rc::Rc,
};

use rgit_kernel::oid::{ObjectKind, Oid};

use crate::{
    ObjectId, Repository,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Filter {
    BlobNone,
    TreeZero,
    BlobLimit(u64),
}

impl Filter {
    pub(crate) fn parse(input: &[u8]) -> Result<Self, Error> {
        match input {
            b"blob:none" => Ok(Self::BlobNone),
            b"tree:0" => Ok(Self::TreeZero),
            _ => {
                let limit = input
                    .strip_prefix(b"blob:limit=")
                    .ok_or(Error::InvalidFilter)?;
                if limit.is_empty() || !limit.iter().all(u8::is_ascii_digit) {
                    return Err(Error::InvalidFilter);
                }
                let limit = std::str::from_utf8(limit)
                    .ok()
                    .and_then(|text| text.parse().ok())
                    .ok_or(Error::InvalidFilter)?;
                Ok(Self::BlobLimit(limit))
            }
        }
    }

    pub(super) fn omits_without_size(self, kind: ObjectKind) -> bool {
        matches!(
            (self, kind),
            (Self::BlobNone | Self::TreeZero, ObjectKind::Blob)
                | (Self::TreeZero, ObjectKind::Tree)
        )
    }

    pub(crate) fn may_omit(self, kind: ObjectKind) -> bool {
        self.omits_without_size(kind)
            || matches!((self, kind), (Self::BlobLimit(_), ObjectKind::Blob))
    }

    pub(super) fn omits(self, kind: ObjectKind, len: usize) -> bool {
        self.omits_without_size(kind)
            || matches!((self, kind), (Self::BlobLimit(limit), ObjectKind::Blob) if len as u64 >= limit)
    }
}

impl fmt::Display for Filter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlobNone => f.write_str("blob:none"),
            Self::TreeZero => f.write_str("tree:0"),
            Self::BlobLimit(limit) => write!(f, "blob:limit={limit}"),
        }
    }
}

pub(crate) fn configured(repo: &store::Repository) -> bool {
    repo.config()
        .get(b"extensions", None, b"partialclone")
        .is_some()
        || repo.config().entries().iter().any(|entry| {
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
    filter: Filter,
) -> Result<(), Error> {
    let current = repo.inner.config();
    let filter = filter.to_string();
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
    set(
        b"remote",
        Some(remote),
        b"partialclonefilter",
        filter.as_bytes(),
    )?;
    if edits.is_empty() && add.is_empty() {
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
    bytes.push(b'\n');
    bytes.extend(add);
    if bytes.len() > store::METADATA_LIMIT {
        return Err(store::Error::Limit("repository config").into());
    }
    Config::parse(bytes.clone())?.format(true)?;
    let common = repo.inner.shared();
    let mut lock = LockFile::acquire_at(common, b"config")?;
    let disk = store::read_optional(common, b"config", store::METADATA_LIMIT)?;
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

pub(crate) fn fetch_missing(
    repo: &store::Repository,
    missing: BTreeSet<Oid>,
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
        if std::env::var_os("GIT_NO_LAZY_FETCH")
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        {
            return Err(Error::Protocol(
                "promisor lazy fetch is disabled by GIT_NO_LAZY_FETCH",
            ));
        }
        let provider = OPTIONS.with(|slot| slot.borrow().clone());
        let options = match provider {
            Some(provider) => provider()?,
            None => Options::default(),
        };
        let repo = Repository {
            inner: repo.clone(),
        };
        let config = repo.inner.config();
        let default = config
            .get(b"extensions", None, b"partialclone")
            .and_then(|entry| entry.value.as_deref());
        let mut remotes = BTreeSet::new();
        for entry in config.entries() {
            if entry.section.as_ref() == b"remote"
                && entry.name == b"promisor"
                && let Some(name) = entry.subsection.as_deref()
                && config
                    .get(b"remote", Some(name), b"promisor")
                    .is_some_and(|last| std::ptr::eq(entry, last))
                && boolean(entry)?
            {
                remotes.insert(name);
            }
        }
        let mut failure = Error::PromisorUnavailable;
        for remote in remotes
            .into_iter()
            .filter(|name| Some(*name) != default)
            .chain(default)
        {
            if config.get(b"remote", Some(remote), b"url").is_none() {
                continue;
            }
            match retrieve(&repo, remote, &missing, &options) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    options.cancellation.check()?;
                    failure = error;
                }
            }
        }
        Err(failure)
    });
    result.map_err(|error| store::Error::Promisor(first, Box::new(error)))
}

/// Materialize the initial checkout using the clone's explicit transport
/// options. Normal reads use the scoped caller options when needed.
pub(super) fn prepare_checkout(
    repo: &Repository,
    tip: ObjectId,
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
    if !reader.contains_local(tree)? {
        retrieve(repo, b"origin", &BTreeSet::from([tree]), options)?;
        reader = store::odb::ReadSession::new(&db);
    }
    trees.push(tree);
    let mut links = 0;
    while let Some(id) = trees.pop() {
        options.cancellation.check()?;
        if !seen.insert(id) {
            continue;
        }
        let tree = reader.read(id)?;
        if seen.len() > 262_144 || tree.kind != ObjectKind::Tree {
            return Err(Error::Protocol("invalid or excessive checkout trees"));
        }
        let edges = super::quarantine::links(repo.object_hash(), &tree)?;
        links += edges.len();
        if links > 4_000_000 {
            return Err(Error::Protocol("checkout exceeds object link limit"));
        }
        for (id, kind) in edges {
            if kind == ObjectKind::Tree {
                trees.push(id);
            } else if !reader.contains_local(id)? {
                missing.insert(id);
                if missing.len() > 262_144 {
                    return Err(Error::Protocol("checkout exceeds missing object limit"));
                }
            }
        }
    }
    if !missing.is_empty() {
        retrieve(repo, b"origin", &missing, options)?;
    }
    Ok(())
}

fn retrieve(
    repo: &Repository,
    name: &[u8],
    missing: &BTreeSet<Oid>,
    options: &Options,
) -> Result<(), Error> {
    let (url, _) = approve(Some(repo), name, false, options)?;
    let root = preflight(repo)?;
    let mut peer = Peer::open(&url, options, Some(repo))?;
    let cancel = peer.cancel();
    let destination = repo.inner.local_object_database()?;
    // Bound the pkt-line request even when the caller batches a large checkout.
    let mut ids = missing.iter().copied().peekable();
    let mut filter = Some(Filter::BlobNone);
    while ids.peek().is_some() {
        let wants = ids.by_ref().take(4096).collect();
        let quarantine = Quarantine::new(&root)?;
        let mut file = quarantine.create_pack()?;
        let empty = BTreeSet::new();
        let mut request = FetchRequest {
            hash: repo.object_hash(),
            wants: &wants,
            previous: &empty,
            depth: Depth::Keep,
            filter,
            haves: &empty,
        };
        let boundaries = match peer.fetch(&request, &[], &mut file) {
            // A server may have disabled filter advertisement since clone.
            Err(Error::FilterUnsupported) => {
                filter = None;
                request.filter = None;
                peer.fetch(&request, &[], &mut file)?
            }
            result => result?,
        };
        if !boundaries.is_empty() {
            return Err(Error::Protocol(
                "promisor object fetch returned shallow boundaries",
            ));
        }
        file.sync_all()?;
        drop(file);
        let (pack, _) = quarantine.validate(
            repo.object_hash(),
            Validation {
                required: &[],
                optional: &[],
                boundaries: &empty,
                previous: &empty,
                destination: Some(&destination),
                filter,
                wants: &wants,
            },
            cancel,
        )?;
        cancel.check()?;
        quarantine.install_with(pack, true, || Ok(()))?;
    }
    Ok(())
}
