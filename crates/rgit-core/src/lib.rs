//! Repository operations. This crate never invokes a Git executable, shell,
//! hook, filter or helper. Mutating operations live in [`write`] and refuse
//! unsupported repository capabilities before changing any state.

use std::{borrow::Cow, cell::RefCell, ffi::OsString, fmt, path::Path, sync::Arc};

use rgit_kernel::oid::{self, HashKind, Oid, hex_byte};

pub use bstr::BStr;

/// A full SHA-1 or SHA-256 object name.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ObjectId {
    Sha1([u8; 20]),
    Sha256([u8; 32]),
}

impl ObjectId {
    pub fn from_hex(hex: &[u8]) -> Result<Self, Error> {
        // Git accepts uppercase hex input as well as its canonical lowercase output.
        if hex.len() != 40 && hex.len() != 64 {
            return Err(rgit_kernel::KernelError::InvalidOid.into());
        }
        let mut lower = [0; 64];
        lower[..hex.len()].copy_from_slice(hex);
        lower[..hex.len()].make_ascii_lowercase();
        Ok(Oid::from_hex(&lower[..hex.len()])?.into())
    }

    pub const fn kind(self) -> HashKind {
        self.oid().kind()
    }

    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Sha1(bytes) => bytes,
            Self::Sha256(bytes) => bytes,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.as_slice()
    }

    pub fn to_hex(&self) -> impl fmt::Display + '_ {
        self
    }

    pub const fn null(kind: HashKind) -> Self {
        match kind {
            HashKind::Sha1 => Self::Sha1([0; 20]),
            HashKind::Sha256 => Self::Sha256([0; 32]),
        }
    }

    pub fn is_null(&self) -> bool {
        *self == Self::null(self.kind())
    }

    pub fn empty_tree(kind: HashKind) -> Self {
        // Digest of the canonical empty tree object, b"tree 0\0".
        match kind {
            HashKind::Sha1 => Self::Sha1([
                0x4b, 0x82, 0x5d, 0xc6, 0x42, 0xcb, 0x6e, 0xb9, 0xa0, 0x60, 0xe5, 0x4b, 0xf8, 0xd6,
                0x92, 0x88, 0xfb, 0xee, 0x49, 0x04,
            ]),
            HashKind::Sha256 => Self::Sha256([
                0x6e, 0xf1, 0x9b, 0x41, 0x22, 0x5c, 0x53, 0x69, 0xf1, 0xc1, 0x04, 0xd4, 0x5d, 0x8d,
                0x85, 0xef, 0xa9, 0xb0, 0x57, 0xb5, 0x3b, 0x14, 0xb4, 0xb9, 0xb9, 0x39, 0xdd, 0x74,
                0xde, 0xcc, 0x53, 0x21,
            ]),
        }
    }

    pub fn is_empty_tree(&self) -> bool {
        *self == Self::empty_tree(self.kind())
    }

    pub(crate) const fn oid(self) -> Oid {
        match self {
            Self::Sha1(bytes) => Oid::Sha1(bytes),
            Self::Sha256(bytes) => Oid::Sha256(bytes),
        }
    }
}

impl From<Oid> for ObjectId {
    fn from(oid: Oid) -> Self {
        match oid {
            Oid::Sha1(bytes) => Self::Sha1(bytes),
            Oid::Sha256(bytes) => Self::Sha256(bytes),
        }
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut hex = [0; 64];
        let bytes = self.as_slice();
        for (pair, &byte) in hex.as_chunks_mut::<2>().0.iter_mut().zip(bytes) {
            *pair = hex_byte(byte);
        }
        f.write_str(std::str::from_utf8(&hex[..bytes.len() * 2]).map_err(|_| fmt::Error)?)
    }
}

/// The four native Git object types.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ObjectKind {
    Tree,
    Blob,
    Commit,
    Tag,
}

impl ObjectKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Commit => "commit",
            Self::Tag => "tag",
        }
    }

    pub(crate) const fn kernel(self) -> oid::ObjectKind {
        match self {
            Self::Tree => oid::ObjectKind::Tree,
            Self::Blob => oid::ObjectKind::Blob,
            Self::Commit => oid::ObjectKind::Commit,
            Self::Tag => oid::ObjectKind::Tag,
        }
    }
}

impl From<oid::ObjectKind> for ObjectKind {
    fn from(kind: oid::ObjectKind) -> Self {
        match kind {
            oid::ObjectKind::Tree => Self::Tree,
            oid::ObjectKind::Blob => Self::Blob,
            oid::ObjectKind::Commit => Self::Commit,
            oid::ObjectKind::Tag => Self::Tag,
        }
    }
}

impl fmt::Display for ObjectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub mod archive;
pub mod blame;
pub mod bomb_guard;
mod branch_query;
pub use bomb_guard::{
    BombGuardError, BombGuardLimit, BombGuardPolicy, DEFAULT_MAX_LOGICAL_ENTRIES,
    DEFAULT_MAX_WRITE_BYTES, apply_process_memory_backstop, is_bomb_guard_config_entry,
    with_external_bomb_guard_config,
};
pub mod bundle;
pub mod check_meta;
pub mod cherry;
pub mod describe;
pub mod environment;
pub mod filter;
pub mod fsmonitor;

pub use branch_query::{BranchListing, BranchSelection, TrackingStatus};
pub use fsx::{
    ExternalFsyncConfig, FsyncComponent, FsyncComponents, FsyncCounts, FsyncMethod, FsyncPolicy,
    current_fsync_policy, measure_fsync, with_external_fsync_config,
    with_external_fsync_config_and_includes, with_fsync_policy, with_permissive_fsync_config,
};
pub mod combined_diff;
mod conversion;
pub mod date_format;
pub mod dates;
mod diff;
mod diff_no_index;
pub mod diff_options;
pub mod diff_plumbing;
pub mod grep;
pub mod history_filter;
pub mod patch_exchange;
pub mod patch_id;
pub mod pathspec;
pub mod plumbing;
mod replace;
#[doc(hidden)]
pub use diff::with_sequential_content_checks;
pub use diff::{
    Combined, DiffChange, DiffEntry, DiffRange, DiffRangeEndpoints, DiffReport, DiffRequest,
    DiffSource, SimilarityOptions, rename_stat_path,
};
pub use diff_no_index::{diff_no_index, diff_no_index_with_hash};
pub use replace::without_objects as without_replace_objects;

mod graph;
pub use graph::{GraphLimits, NoSuchRef};
mod index_ext;
pub use index_ext::policy::{SplitRequest, UntrackedCacheProbe, UntrackedRequest};
mod inspection;
mod query_list;
pub use query_list::{
    FileListing, FileSelection, LineEndings, ListingError, TreeListing, TreeSelection, TreeWalk,
};
pub mod last_modified;
pub mod log_show;
pub mod mailmap;
pub mod maintenance;
pub mod name_rev;
mod pack_owner;
pub mod range_diff;
pub mod ref_format;
pub mod ref_validation;
pub mod reflog;
pub mod replay;
pub mod rev_list;
pub mod shortlog;
pub mod signing;
pub use inspection::IndexEntry;
mod rename;
pub use rename::Rename;
pub use rename::RenameWarning;
mod status;
pub mod status_long;
pub use status::{
    BranchStatus, IgnoredMode, StatusEntry, StatusOptions, StatusReport, StatusVersion,
    SubmoduleFlags, TrackedStatus, UntrackedMode,
};
#[doc(hidden)]
pub use status::{StatusPerfCounters, measure_status_perf};
mod fsx;
pub mod reftable;
pub mod store;
pub mod submodule;
pub mod text_plumbing;
pub mod trailers;
pub mod transport;
pub mod url_parse;
pub mod write;

/// Operation errors retain their underlying causes.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    Store(Box<store::Error>),
    Kernel(rgit_kernel::KernelError),
    UnexpectedKind {
        expected: ObjectKind,
        actual: ObjectKind,
    },
    PeelLimit,
    UnsupportedFormat(i64),
    UnsupportedExtension(String),
    Io(std::io::Error),
    InvalidShallow,
    InvalidRangeDiff,
    GraphLimit {
        resource: &'static str,
        limit: usize,
    },
    GraphCycle,
    UnsupportedHistory(&'static str),
    OctopusConflict,
    UnsupportedCapability(&'static str),
    MissingDiffPath(Vec<u8>),
    /// A requested path was not found in the given revision (or `HEAD`).
    MissingPath {
        path: Vec<u8>,
        revision: Vec<u8>,
    },
    /// A tracked path could not be stat'd in the working tree.
    MissingWorktreePath(Vec<u8>),
    InvalidPath(Vec<u8>),
    MultipleConfigValues(Vec<u8>),
    /// Another writer holds this lock file; nothing was changed.
    Locked(std::path::PathBuf),
    /// The destination already exists and the operation does not overwrite it.
    AlreadyExists(std::path::PathBuf),
    /// Compare-and-swap reference update found a different current value.
    RefConflict {
        name: Vec<u8>,
        expected: Option<ObjectId>,
        actual: Option<ObjectId>,
    },
    /// A referenced object is absent from the object database.
    MissingObject(ObjectId),
    InvalidRefName(Vec<u8>),
    /// The index contains conflict stages, so no tree can be written.
    UnmergedIndex,
    NothingToCommit,
    /// A failure with another typed source.
    Other(Box<dyn std::error::Error + Send + Sync + 'static>),
    /// A test-only failpoint injected this error (feature `failpoints`).
    Injected(&'static str),
    /// Default-on tree-expansion or write-size bomb guard refused the operation.
    BombGuard(Box<bomb_guard::BombGuardError>),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => write!(f, "{error}"),
            Self::Kernel(error) => write!(f, "invalid repository data or operation: {error:?}"),
            Self::UnexpectedKind { expected, actual } => {
                write!(f, "expected {expected}, found {actual}")
            }
            Self::PeelLimit => write!(f, "object peeling exceeded 64 steps"),
            Self::UnsupportedFormat(version) => {
                write!(f, "unsupported repository format version: {version}")
            }
            Self::UnsupportedExtension(name) => {
                write!(f, "unsupported repository extension: {name}")
            }
            Self::Io(error) => write!(f, "I/O failure: {error}"),
            Self::InvalidShallow => write!(f, "invalid shallow boundary object ID"),
            Self::InvalidRangeDiff => f.write_str("need two commit ranges"),
            Self::GraphLimit { resource, limit } => {
                write!(f, "commit graph exceeds {resource} limit ({limit})")
            }
            Self::GraphCycle => write!(f, "commit graph contains a cycle"),
            Self::UnsupportedCapability(feature) => write!(f, "unsupported capability: {feature}"),
            Self::MissingDiffPath(path) => {
                write!(f, "No such path '{}' in the diff", BStr::new(path))
            }
            Self::MissingPath { path, revision } => {
                write!(
                    f,
                    "no such path '{}' in {}",
                    BStr::new(path),
                    BStr::new(revision)
                )
            }
            Self::MissingWorktreePath(path) => {
                write!(
                    f,
                    "Cannot lstat '{}': No such file or directory",
                    BStr::new(path)
                )
            }
            Self::MultipleConfigValues(key) => write!(f, "{} has multiple values", BStr::new(key)),
            Self::InvalidPath(path) => write!(f, "unsafe repository path: {:?}", BStr::new(path)),
            Self::UnsupportedHistory(feature) => {
                write!(f, "unsupported history feature: {feature}")
            }
            Self::OctopusConflict => f.write_str("Simple merge did not work"),
            Self::Locked(path) => write!(
                f,
                "unable to create '{}': lock file exists; another rgit or git process may be running",
                path.display()
            ),
            Self::AlreadyExists(path) => write!(f, "already exists: {}", path.display()),
            Self::RefConflict {
                name,
                expected,
                actual,
            } => {
                let show = |id: &Option<ObjectId>| {
                    id.map_or_else(|| "(absent)".to_owned(), |id| id.to_string())
                };
                write!(
                    f,
                    "reference {:?} changed concurrently: expected {}, found {}",
                    BStr::new(name),
                    show(expected),
                    show(actual)
                )
            }
            Self::MissingObject(id) => write!(f, "object {id} is missing"),
            Self::InvalidRefName(name) => {
                write!(f, "invalid reference name: {:?}", BStr::new(name))
            }
            Self::UnmergedIndex => write!(f, "index contains unmerged entries"),
            Self::NothingToCommit => write!(f, "nothing to commit"),
            Self::Other(error) => write!(f, "{error}"),
            Self::Injected(name) => write!(f, "injected failure at {name}"),
            Self::BombGuard(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error.as_ref()),
            Self::Io(error) => Some(error),
            Self::Other(error) => Some(error.as_ref()),
            Self::BombGuard(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<store::Error> for Error {
    fn from(error: store::Error) -> Self {
        match error {
            store::Error::Filesystem(error) => error,
            store::Error::Io(error) => Self::Io(error),
            store::Error::Kernel(error) => Self::Kernel(error),
            store::Error::MissingObject(id) => Self::MissingObject(id.into()),
            store::Error::UnexpectedKind { expected, actual } => Self::UnexpectedKind {
                expected: expected.into(),
                actual: actual.into(),
            },
            store::Error::UnsupportedFormat(version) => Self::UnsupportedFormat(version),
            store::Error::UnsupportedExtension(name) => {
                Self::UnsupportedExtension(String::from_utf8_lossy(&name).into_owned())
            }
            _ => Self::Store(Box::new(error)),
        }
    }
}

impl From<rgit_kernel::KernelError> for Error {
    fn from(error: rgit_kernel::KernelError) -> Self {
        Self::Kernel(error)
    }
}

thread_local! {
    static CONFIG_OVERRIDES: RefCell<Option<Arc<store::config::Config>>> =
        const { RefCell::new(None) };
}

fn parse_config_overrides(
    overrides: &[OsString],
) -> Result<Option<Arc<store::config::Config>>, Error> {
    if overrides.is_empty() {
        return Ok(None);
    }
    let mut entries = Vec::with_capacity(overrides.len());
    for pair_bytes in overrides {
        entries.push(store::config_stack::pair(pair_bytes.as_encoded_bytes())?);
    }
    Ok(Some(Arc::new(store::config::Config::from_entries(entries))))
}

pub(crate) fn config_overrides() -> Option<Arc<store::config::Config>> {
    CONFIG_OVERRIDES.with_borrow(Clone::clone)
}

/// Run `operation` with parsed CLI `-c key=value` overrides taking highest
/// precedence over worktree and repository-local configuration on this thread.
///
/// Repeated keys follow Git's last-wins semantics with ASCII case-insensitive
/// section and variable matching; previous overrides are restored on exit.
pub fn with_config_overrides<T>(
    overrides: &[OsString],
    operation: impl FnOnce() -> T,
) -> Result<T, Error> {
    struct Restore(Option<Arc<store::config::Config>>);

    impl Drop for Restore {
        fn drop(&mut self) {
            CONFIG_OVERRIDES.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }

    let parsed = parse_config_overrides(overrides)?;
    let policy = {
        let external = fsx::external_fsync_config();
        let pre = external.as_deref().map_or(&[][..], |cfg| &cfg.pre_repo);
        let env_cmd = external.as_deref().map_or(&[][..], |cfg| &cfg.env_command);
        let cli = parsed
            .as_deref()
            .map_or(&[][..], store::config::Config::entries);
        match FsyncPolicy::resolve_entries(pre.iter().chain(env_cmd.iter()).chain(cli.iter())) {
            Ok(policy) => policy,
            Err(_) if fsx::allow_invalid_fsync_config() => FsyncPolicy::default(),
            Err(error) => return Err(error.into()),
        }
    };
    let previous = CONFIG_OVERRIDES.with(|slot| slot.replace(parsed));
    let _restore = Restore(previous);
    let _fsync = fsx::enter_fsync_policy(policy);
    Ok(operation())
}

/// A repository opened with only repository-local configuration.
///
/// Global configuration, includes and repository-selection environment variables
/// are deliberately outside the initial compatibility contract.
pub struct Repository {
    inner: store::Repository,
}

/// An object's uncompressed type and byte length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    pub kind: ObjectKind,
    pub size: u64,
}

/// A direct or resolved symbolic reference, without peeling annotated tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub name: Vec<u8>,
    pub id: ObjectId,
}

impl Repository {
    /// Discover a repository at `directory` or an ancestor without changing cwd.
    pub fn discover(directory: impl AsRef<Path>) -> Result<Self, Error> {
        Ok(Self {
            inner: store::Repository::discover(directory)?,
        })
    }

    pub fn git_dir(&self) -> &Path {
        self.inner.git_dir()
    }

    pub fn work_dir(&self) -> Option<&Path> {
        self.inner.work_dir()
    }

    pub fn object_hash(&self) -> HashKind {
        self.inner.format().hash
    }

    /// Run `operation` with CLI `-c key=value` configuration overrides active
    /// for `Repository` config lookups on this thread.
    pub fn with_config_overrides<T>(
        overrides: &[OsString],
        operation: impl FnOnce() -> T,
    ) -> Result<T, Error> {
        crate::with_config_overrides(overrides, operation)
    }

    fn with_override_entry<R>(
        key: &str,
        visit: impl FnOnce(&store::config::Entry) -> R,
    ) -> Option<R> {
        let (section, subsection, name) = store::config_stack::split_key(key.as_bytes()).ok()?;
        CONFIG_OVERRIDES.with_borrow(|slot| {
            let config = slot.as_ref()?;
            let entry = config.get(section, subsection, name)?;
            Some(visit(entry))
        })
    }

    fn config_entry(&self, key: &str) -> Option<(&store::config::Config, &store::config::Entry)> {
        let (section, name) = key.split_once('.')?;
        self.inner
            .worktree_config()
            .into_iter()
            .chain(std::iter::once(self.inner.config()))
            .find_map(|config| {
                Some((
                    config,
                    config.get(section.as_bytes(), None, name.as_bytes())?,
                ))
            })
    }

    pub(crate) fn config_value(&self, key: &str) -> Option<&[u8]> {
        self.config_entry(key)
            .map(|(_, entry)| entry.value.as_deref().unwrap_or_default())
    }

    pub(crate) fn config_cow(&self, key: &str) -> Option<Cow<'_, [u8]>> {
        if let Some(value) = Self::with_override_entry(key, |entry| {
            entry.value.as_deref().unwrap_or_default().to_vec()
        }) {
            return Some(Cow::Owned(value));
        }
        self.config_value(key).map(Cow::Borrowed)
    }

    /// The configured `merge.conflictStyle`. An unknown style is refused
    /// before any merge writes.
    pub fn conflict_style(&self) -> Result<rgit_kernel::merge::ConflictStyle, Error> {
        match self.config_cow("merge.conflictstyle") {
            None => Ok(rgit_kernel::merge::ConflictStyle::Merge),
            Some(value) => rgit_kernel::merge::ConflictStyle::parse(value.as_ref())
                .ok_or(Error::UnsupportedCapability("unknown merge.conflictStyle")),
        }
    }

    /// A repository-local configuration value as raw bytes, if set (honoring
    /// active CLI `-c` overrides).
    pub fn config_bytes(&self, key: &str) -> Option<Vec<u8>> {
        if let Some(value) = Self::with_override_entry(key, |entry| {
            entry.value.as_deref().unwrap_or_default().to_vec()
        }) {
            return Some(value);
        }
        self.config_value(key).map(<[u8]>::to_vec)
    }

    pub fn config_bool(&self, key: &str) -> Result<Option<bool>, Error> {
        if let Some(value) = Self::with_override_entry(key, store::config::Entry::boolean) {
            return Ok(Some(value?));
        }
        self.config_entry(key).map_or(Ok(None), |(config, entry)| {
            Ok(config.boolean(&entry.section, &entry.name)?)
        })
    }

    /// Resolve the effective [`FsyncPolicy`] for this repository from system,
    /// global, repository-local, worktree, environment, and CLI `-c` config.
    pub fn fsync_policy(&self) -> Result<FsyncPolicy, Error> {
        Ok(self.inner.fsync_policy()?)
    }

    /// Activate this repository's resolved [`FsyncPolicy`] on the current
    /// thread until the returned guard is dropped.
    pub(crate) fn enter_fsync_policy(&self) -> Result<fsx::FsyncPolicyGuard, Error> {
        Ok(self.inner.enter_fsync_policy()?)
    }

    pub fn is_bare(&self) -> bool {
        self.inner.settings().bare
    }

    pub fn resolve(&self, revision: &BStr) -> Result<ObjectId, Error> {
        let bytes: &[u8] = revision.as_ref();
        let (base, path) = bytes
            .iter()
            .position(|&byte| byte == b':')
            .map_or((bytes, None), |offset| {
                (&bytes[..offset], Some(&bytes[offset + 1..]))
            });
        if base.is_empty()
            && let Some(spec) = path
        {
            let (stage, path) = match spec {
                [digit @ b'0'..=b'3', b':', rest @ ..] => (*digit - b'0', rest),
                _ => (0, spec),
            };
            let index = self.read_index_view(&self.git_dir_anchor()?)?;
            let start = index.lower_bound(path);
            return (start..start + 4)
                .filter_map(|pos| index.get(pos))
                .find(|row| row.path == path && row.stage == stage)
                .map(|row| row.id)
                .ok_or_else(|| Error::MissingDiffPath(path.to_vec()));
        }
        let oid = self.inner.resolve(base)?;
        let Some(path) = path else {
            return Ok(oid.into());
        };
        let db = self.inner.object_database()?;
        self.resolve_tree_path(&mut store::odb::ReadSession::new(&db), oid, path)
    }

    pub(crate) fn resolve_tree_path(
        &self,
        reader: &mut store::odb::ReadSession<&store::odb::ObjectDatabase>,
        oid: oid::Oid,
        path: &[u8],
    ) -> Result<ObjectId, Error> {
        let (mut oid, mut directory) = reader.peel(oid, Some(oid::ObjectKind::Tree))?;
        if path.is_empty() {
            return Ok(oid.into());
        }
        inspection::validate_path(path)?;
        let mut parts = path.split(|&byte| byte == b'/').peekable();
        while let Some(component) = parts.next() {
            let entry = inspection::decode_tree(&directory.data, self.object_hash())?
                .into_iter()
                .find(|entry| entry.name == component)
                .ok_or(store::Error::Malformed("Path is absent from the tree"))?;
            oid = entry.oid;
            if parts.peek().is_none() {
                break;
            }
            if entry.mode != rgit_kernel::tree::TreeMode::Tree {
                return Err(inspection::store_corrupt("Path component is not a tree"));
            }
            directory = reader.read(oid)?;
            if directory.kind != oid::ObjectKind::Tree {
                return Err(Error::UnexpectedKind {
                    expected: ObjectKind::Tree,
                    actual: directory.kind.into(),
                });
            }
        }
        Ok(oid.into())
    }

    pub fn object_info(&self, revision: &BStr) -> Result<ObjectInfo, Error> {
        let mut reader = plumbing::ObjectReader::new(self)?;
        let id = reader.resolve_for_read(revision)?;
        reader.info_by_id(id)
    }

    /// Read raw object data, peeling only when needed to obtain `kind`.
    pub fn object_data(&self, revision: &BStr, kind: ObjectKind) -> Result<Vec<u8>, Error> {
        let id = self.resolve(revision)?;
        let (_, object) = self
            .inner
            .object_database()?
            .peel(id.oid(), kind.kernel())?;
        Ok(object.data)
    }

    /// Collect before returning so an iterator error never becomes partial success.
    pub fn references(&self) -> Result<Vec<Reference>, Error> {
        Ok(self
            .inner
            .references()?
            .into_iter()
            .map(|reference| Reference {
                name: reference.name,
                id: reference.oid.into(),
            })
            .collect())
    }
}

#[cfg(test)]
fn tenfold_budget(label: &str, small: usize, large: usize, ratio: usize) {
    eprintln!("{label}: {small} -> {large}");
    assert!(
        small > 0 && large > 0 && large <= small * ratio,
        "{label}: tenfold input cost {small} -> {large} (limit {ratio}x)"
    );
}
