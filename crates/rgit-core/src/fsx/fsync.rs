//! Git-compatible `core.fsync`, `core.fsyncMethod`, and deprecated
//! `core.fsyncObjectFiles` policy parsing, resolution, and deterministic
//! durability counters (PWR-987).

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::store::Error as StoreError;
use crate::store::config::{self, Entry};

/// Repository component whose files and containing directories can be synced
/// independently under `core.fsync`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FsyncComponent {
    LooseObject = 0,
    Pack = 1,
    PackMetadata = 2,
    CommitGraph = 3,
    Index = 4,
    Reference = 5,
    Worktree = 6,
    DerivedMetadata = 7,
}

impl FsyncComponent {
    pub const ALL: [Self; 8] = [
        Self::LooseObject,
        Self::Pack,
        Self::PackMetadata,
        Self::CommitGraph,
        Self::Index,
        Self::Reference,
        Self::Worktree,
        Self::DerivedMetadata,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn bit(self) -> u8 {
        1u8 << (self as u8)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::LooseObject => "loose-object",
            Self::Pack => "pack",
            Self::PackMetadata => "pack-metadata",
            Self::CommitGraph => "commit-graph",
            Self::Index => "index",
            Self::Reference => "reference",
            Self::Worktree => "worktree",
            Self::DerivedMetadata => "derived-metadata",
        }
    }
}

/// Bitmask of enabled [`FsyncComponent`]s.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FsyncComponents(u8);

impl FsyncComponents {
    pub const EMPTY: Self = Self(0);
    pub const LOOSE_OBJECT: Self = Self(FsyncComponent::LooseObject.bit());
    pub const PACK: Self = Self(FsyncComponent::Pack.bit());
    pub const PACK_METADATA: Self = Self(FsyncComponent::PackMetadata.bit());
    pub const COMMIT_GRAPH: Self = Self(FsyncComponent::CommitGraph.bit());
    pub const INDEX: Self = Self(FsyncComponent::Index.bit());
    pub const REFERENCE: Self = Self(FsyncComponent::Reference.bit());
    pub const WORKTREE: Self = Self(FsyncComponent::Worktree.bit());
    pub const DERIVED_METADATA: Self = Self(FsyncComponent::DerivedMetadata.bit());

    pub const OBJECTS: Self = Self(Self::LOOSE_OBJECT.0 | Self::PACK.0);
    pub const DERIVED_METADATA_GROUP: Self =
        Self(Self::PACK_METADATA.0 | Self::COMMIT_GRAPH.0 | Self::DERIVED_METADATA.0);
    pub const COMMITTED: Self = Self(Self::OBJECTS.0 | Self::DERIVED_METADATA_GROUP.0);
    pub const ADDED: Self = Self(Self::COMMITTED.0 | Self::INDEX.0);
    /// Platform default matching C Git's `committed,-loose-object`:
    /// syncs packs, pack metadata, commit-graph, and derived metadata;
    /// does not sync loose objects, index, references, or worktree files.
    pub const DEFAULT: Self = Self(Self::COMMITTED.0 & !Self::LOOSE_OBJECT.0);
    pub const ALL: Self = Self(0xFF);

    pub const fn from_component(component: FsyncComponent) -> Self {
        Self(component.bit())
    }

    pub const fn contains(self, component: FsyncComponent) -> bool {
        (self.0 & component.bit()) != 0
    }

    pub fn insert(&mut self, component: FsyncComponent) {
        self.0 |= component.bit();
    }

    pub fn remove(&mut self, component: FsyncComponent) {
        self.0 &= !component.bit();
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn bits(self) -> u8 {
        self.0
    }
}

impl Default for FsyncComponents {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Strategy used to flush synced files and directories (`core.fsyncMethod`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FsyncMethod {
    /// Plain `fsync(2)` on Unix/macOS (`File::sync_all()` on Windows). Default.
    #[default]
    Fsync,
    /// Page-cache writeout without full drive-cache flush (`fsync(2)` on macOS,
    /// `fdatasync(2)` with `fsync(2)` fallback on Linux, `File::sync_all()` on Windows).
    WriteoutOnly,
    /// Bulk page-cache writeout followed by a single drive barrier (`settle`)
    /// before publication.
    Batch,
    /// Explicit full drive-cache flush (`File::sync_all()`, issuing `F_FULLFSYNC`
    /// on macOS).
    Full,
}

impl FsyncMethod {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Fsync => "fsync",
            Self::WriteoutOnly => "writeout-only",
            Self::Batch => "batch",
            Self::Full => "full",
        }
    }
}

/// Effective durability policy resolved from Git configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FsyncPolicy {
    pub components: FsyncComponents,
    pub method: FsyncMethod,
}

impl Default for FsyncPolicy {
    fn default() -> Self {
        Self {
            components: FsyncComponents::DEFAULT,
            method: FsyncMethod::Fsync,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObjectFilesSetting {
    False,
    True,
    Batch,
}

impl FsyncPolicy {
    pub const fn none() -> Self {
        Self {
            components: FsyncComponents::EMPTY,
            method: FsyncMethod::Fsync,
        }
    }

    pub const fn all(method: FsyncMethod) -> Self {
        Self {
            components: FsyncComponents::ALL,
            method,
        }
    }

    pub const fn should_sync(self, component: FsyncComponent) -> bool {
        self.components.contains(component)
    }

    /// Whether `entry` is one of `core.fsync`, `core.fsyncMethod`, or
    /// `core.fsyncObjectFiles` (ASCII case-insensitive, no subsection).
    pub fn is_fsync_key(entry: &Entry) -> bool {
        entry.subsection.is_none()
            && entry.section.eq_ignore_ascii_case(b"core")
            && (entry.name.eq_ignore_ascii_case(b"fsync")
                || entry.name.eq_ignore_ascii_case(b"fsyncmethod")
                || entry.name.eq_ignore_ascii_case(b"fsyncobjectfiles"))
    }

    /// Parse a single `core.fsync` value starting from [`FsyncComponents::DEFAULT`].
    pub fn parse_components(value: &[u8]) -> Result<FsyncComponents, StoreError> {
        Self::apply_components(FsyncComponents::DEFAULT, value)
    }

    /// Apply a single `core.fsync` comma-separated list onto `current`.
    ///
    /// Empty string resets to [`FsyncComponents::DEFAULT`]. Tokens are matched
    /// ASCII case-insensitively from left to right (last-wins). Unknown tokens
    /// or negated `none`/`default` fail closed with a typed config error.
    pub fn apply_components(
        mut current: FsyncComponents,
        value: &[u8],
    ) -> Result<FsyncComponents, StoreError> {
        if value.is_empty() {
            return Ok(FsyncComponents::DEFAULT);
        }
        for raw_token in value.split(|&byte| byte == b',') {
            if raw_token.is_empty() {
                continue;
            }
            let (negated, name) = match raw_token.strip_prefix(b"-") {
                Some(rest) => (true, rest),
                None => (false, raw_token),
            };
            if name.is_empty() {
                return Err(StoreError::Malformed("core.fsync component"));
            }
            let lower = name.to_ascii_lowercase();
            match lower.as_slice() {
                b"none" => {
                    if negated {
                        return Err(StoreError::Malformed("core.fsync component"));
                    }
                    current = FsyncComponents::EMPTY;
                }
                b"default" => {
                    if negated {
                        return Err(StoreError::Malformed("core.fsync component"));
                    }
                    current = FsyncComponents::DEFAULT;
                }
                _ => {
                    let mask = match lower.as_slice() {
                        b"all" => FsyncComponents::ALL,
                        b"committed" => FsyncComponents::COMMITTED,
                        b"added" => FsyncComponents::ADDED,
                        b"objects" => FsyncComponents::OBJECTS,
                        b"derived-metadata" => FsyncComponents::DERIVED_METADATA_GROUP,
                        b"loose-object" => FsyncComponents::LOOSE_OBJECT,
                        b"pack" => FsyncComponents::PACK,
                        b"pack-metadata" | b"multi-pack-index" | b"bitmap" => {
                            FsyncComponents::PACK_METADATA
                        }
                        b"commit-graph" => FsyncComponents::COMMIT_GRAPH,
                        b"index" => FsyncComponents::INDEX,
                        b"reference" => FsyncComponents::REFERENCE,
                        b"worktree" => FsyncComponents::WORKTREE,
                        _ => return Err(StoreError::Malformed("core.fsync component")),
                    };
                    if negated {
                        current = current.difference(mask);
                    } else {
                        current = current.union(mask);
                    }
                }
            }
        }
        Ok(current)
    }

    /// Parse `core.fsyncMethod` (ASCII case-insensitive). Unknown or empty values
    /// fail closed with a typed config error.
    pub fn parse_method(value: &[u8]) -> Result<FsyncMethod, StoreError> {
        match value.to_ascii_lowercase().as_slice() {
            b"fsync" => Ok(FsyncMethod::Fsync),
            b"writeout-only" => Ok(FsyncMethod::WriteoutOnly),
            b"batch" => Ok(FsyncMethod::Batch),
            b"full" => Ok(FsyncMethod::Full),
            _ => Err(StoreError::Malformed("core.fsyncMethod value")),
        }
    }

    /// Resolve `core.fsync`, `core.fsyncMethod`, and deprecated
    /// `core.fsyncObjectFiles` across an ordered sequence of config entries
    /// (lowest to highest precedence: system -> global -> local -> worktree -> command).
    pub fn resolve_entries<'a>(
        entries: impl IntoIterator<Item = &'a Entry>,
    ) -> Result<Self, StoreError> {
        let mut components = FsyncComponents::DEFAULT;
        let mut saw_core_fsync = false;
        let mut method: Option<FsyncMethod> = None;
        let mut object_files: Option<ObjectFilesSetting> = None;

        for entry in entries {
            if entry.subsection.is_some() || !entry.section.eq_ignore_ascii_case(b"core") {
                continue;
            }
            if entry.name.eq_ignore_ascii_case(b"fsync") {
                let value = entry
                    .value
                    .as_deref()
                    .ok_or(StoreError::Malformed("missing value for 'core.fsync'"))?;
                components = Self::apply_components(components, value)?;
                saw_core_fsync = true;
            } else if entry.name.eq_ignore_ascii_case(b"fsyncmethod") {
                let value = entry.value.as_deref().ok_or(StoreError::Malformed(
                    "missing value for 'core.fsyncMethod'",
                ))?;
                method = Some(Self::parse_method(value)?);
            } else if entry.name.eq_ignore_ascii_case(b"fsyncobjectfiles") {
                object_files = Some(match entry.value.as_deref() {
                    None => ObjectFilesSetting::True,
                    Some(raw) if raw.eq_ignore_ascii_case(b"batch") => ObjectFilesSetting::Batch,
                    Some(_) => {
                        if config::boolean(entry)? {
                            ObjectFilesSetting::True
                        } else {
                            ObjectFilesSetting::False
                        }
                    }
                });
            }
        }

        if !saw_core_fsync {
            match object_files {
                Some(ObjectFilesSetting::True) => {
                    components.insert(FsyncComponent::LooseObject);
                }
                Some(ObjectFilesSetting::Batch) => {
                    components.insert(FsyncComponent::LooseObject);
                    if method.is_none() {
                        method = Some(FsyncMethod::Batch);
                    }
                }
                Some(ObjectFilesSetting::False) => {
                    components.remove(FsyncComponent::LooseObject);
                }
                None => {}
            }
        }

        Ok(Self {
            components,
            method: method.unwrap_or(FsyncMethod::Fsync),
        })
    }
}

/// System/global and environment-command `core.fsync*` config entries provided
/// by the CLI so repository-scoped resolution preserves exact Git config
/// precedence without re-reading system or global config files.
#[derive(Clone, Debug, Default)]
pub struct ExternalFsyncConfig {
    pub pre_repo: Vec<Entry>,
    pub env_command: Vec<Entry>,
    pub has_conditional_include: bool,
}

thread_local! {
    static ACTIVE_FSYNC_POLICY: Cell<FsyncPolicy> = Cell::new(FsyncPolicy::default());
    static FSYNC_POLICY_OVERRIDE: Cell<Option<FsyncPolicy>> = const { Cell::new(None) };
    static ALLOW_INVALID_FSYNC_CONFIG: Cell<bool> = const { Cell::new(false) };
    static EXTERNAL_FSYNC_CONFIG: RefCell<Option<Arc<ExternalFsyncConfig>>> =
        const { RefCell::new(None) };
    static CURRENT_FSYNC_SCOPE: RefCell<Option<Arc<FsyncScope>>> =
        const { RefCell::new(None) };
}

static ACTIVE_FSYNC_SCOPES: AtomicUsize = AtomicUsize::new(0);

/// Whether invalid `core.fsync*` configuration is temporarily tolerated
/// (used only by `rgit config` so broken values can be inspected or unset).
pub(crate) fn allow_invalid_fsync_config() -> bool {
    ALLOW_INVALID_FSYNC_CONFIG.get()
}

/// Temporarily tolerate invalid `core.fsync*` config during `rgit config`
/// so operators can inspect or unset malformed entries.
pub fn with_permissive_fsync_config<T>(operation: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            ALLOW_INVALID_FSYNC_CONFIG.set(self.0);
        }
    }
    let _restore = Restore(ALLOW_INVALID_FSYNC_CONFIG.replace(true));
    operation()
}

/// Return the [`FsyncPolicy`] currently active on this thread.
pub fn current_fsync_policy() -> FsyncPolicy {
    FSYNC_POLICY_OVERRIDE
        .get()
        .unwrap_or_else(|| ACTIVE_FSYNC_POLICY.get())
}

/// RAII guard restoring the previous thread-local [`FsyncPolicy`] on drop.
pub(crate) struct FsyncPolicyGuard {
    previous: FsyncPolicy,
}

impl Drop for FsyncPolicyGuard {
    fn drop(&mut self) {
        ACTIVE_FSYNC_POLICY.set(self.previous);
    }
}

/// Activate `policy` on the current thread until the returned guard drops.
pub(crate) fn enter_fsync_policy(policy: FsyncPolicy) -> FsyncPolicyGuard {
    let previous = ACTIVE_FSYNC_POLICY.replace(policy);
    FsyncPolicyGuard { previous }
}

/// Execute `operation` with `policy` explicitly forced on the current thread,
/// taking precedence over repository-local `core.fsync*` settings for the
/// duration of the closure.
pub fn with_fsync_policy<T>(policy: FsyncPolicy, operation: impl FnOnce() -> T) -> T {
    struct Restore(Option<FsyncPolicy>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FSYNC_POLICY_OVERRIDE.set(self.0);
        }
    }
    let _restore = Restore(FSYNC_POLICY_OVERRIDE.replace(Some(policy)));
    operation()
}

pub(crate) fn external_fsync_config() -> Option<Arc<ExternalFsyncConfig>> {
    EXTERNAL_FSYNC_CONFIG.with_borrow(Clone::clone)
}

/// Scope system/global (`pre_repo`) and `GIT_CONFIG_*` (`env_command`)
/// `core.fsync*` entries to the current thread and activate `base_policy`
/// as the non-overriding baseline while running `operation`.
pub fn with_external_fsync_config<T>(
    pre_repo: Vec<Entry>,
    env_command: Vec<Entry>,
    base_policy: FsyncPolicy,
    operation: impl FnOnce() -> T,
) -> T {
    with_external_fsync_config_and_includes(pre_repo, env_command, false, base_policy, operation)
}

/// Variant of [`with_external_fsync_config`] that records whether external
/// system, global, or environment configuration contained `[includeIf]`
/// sections requiring repository-scoped re-evaluation.
pub fn with_external_fsync_config_and_includes<T>(
    pre_repo: Vec<Entry>,
    env_command: Vec<Entry>,
    has_conditional_include: bool,
    base_policy: FsyncPolicy,
    operation: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Arc<ExternalFsyncConfig>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            EXTERNAL_FSYNC_CONFIG.replace(self.0.take());
        }
    }
    let next = if pre_repo.is_empty() && env_command.is_empty() && !has_conditional_include {
        None
    } else {
        Some(Arc::new(ExternalFsyncConfig {
            pre_repo,
            env_command,
            has_conditional_include,
        }))
    };
    let _restore = Restore(EXTERNAL_FSYNC_CONFIG.replace(next));
    let _policy = enter_fsync_policy(base_policy);
    operation()
}

/// Deterministic count of actual durability syscalls executed within a
/// [`measure_fsync`] scope (including scoped worker threads).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FsyncCounts {
    pub file_syncs: usize,
    pub dir_syncs: usize,
    /// Dedicated drive-barrier syscalls executed by `fsx::settle` in `batch` mode.
    pub settle_barriers: usize,
    /// Total full drive-cache flush barriers (`F_FULLFSYNC` on macOS from either
    /// `FsyncMethod::Full` or `FsyncMethod::Batch` `settle`). Subset of
    /// `file_syncs + dir_syncs + settle_barriers`; not added again in `total_syncs`.
    pub full_barriers: usize,
    pub file_syncs_by_component: [usize; 8],
    pub dir_syncs_by_component: [usize; 8],
}

impl FsyncCounts {
    pub const fn total_syncs(self) -> usize {
        self.file_syncs + self.dir_syncs + self.settle_barriers
    }

    pub const fn file_syncs_for(self, component: FsyncComponent) -> usize {
        self.file_syncs_by_component[component.index()]
    }

    pub const fn dir_syncs_for(self, component: FsyncComponent) -> usize {
        self.dir_syncs_by_component[component.index()]
    }
}

#[derive(Default)]
pub(crate) struct FsyncScope {
    file_syncs: AtomicUsize,
    dir_syncs: AtomicUsize,
    settle_barriers: AtomicUsize,
    full_barriers: AtomicUsize,
    file_by_component: [AtomicUsize; 8],
    dir_by_component: [AtomicUsize; 8],
}

pub(crate) struct FsyncScopeGuard {
    previous: Option<Arc<FsyncScope>>,
    active: bool,
}

impl Drop for FsyncScopeGuard {
    fn drop(&mut self) {
        if self.active {
            CURRENT_FSYNC_SCOPE.replace(self.previous.take());
            ACTIVE_FSYNC_SCOPES.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

pub(crate) fn current_fsync_scope() -> Option<Arc<FsyncScope>> {
    if ACTIVE_FSYNC_SCOPES.load(Ordering::Relaxed) == 0 {
        return None;
    }
    CURRENT_FSYNC_SCOPE.with_borrow(Clone::clone)
}

pub(crate) fn enter_fsync_scope(scope: Option<Arc<FsyncScope>>) -> FsyncScopeGuard {
    let Some(scope) = scope else {
        return FsyncScopeGuard {
            previous: None,
            active: false,
        };
    };
    ACTIVE_FSYNC_SCOPES.fetch_add(1, Ordering::Relaxed);
    let previous = CURRENT_FSYNC_SCOPE.replace(Some(scope));
    FsyncScopeGuard {
        previous,
        active: true,
    }
}

/// Measure all file syncs, directory syncs, and full barriers executed during
/// `operation` on this thread and any scoped worker threads that inherit it.
pub fn measure_fsync<T>(operation: impl FnOnce() -> T) -> (T, FsyncCounts) {
    let scope = Arc::new(FsyncScope::default());
    let guard = enter_fsync_scope(Some(Arc::clone(&scope)));
    let result = operation();
    drop(guard);
    let mut file_syncs_by_component = [0usize; 8];
    let mut dir_syncs_by_component = [0usize; 8];
    for component in FsyncComponent::ALL {
        let idx = component.index();
        file_syncs_by_component[idx] = scope.file_by_component[idx].load(Ordering::Relaxed);
        dir_syncs_by_component[idx] = scope.dir_by_component[idx].load(Ordering::Relaxed);
    }
    let counts = FsyncCounts {
        file_syncs: scope.file_syncs.load(Ordering::Relaxed),
        dir_syncs: scope.dir_syncs.load(Ordering::Relaxed),
        settle_barriers: scope.settle_barriers.load(Ordering::Relaxed),
        full_barriers: scope.full_barriers.load(Ordering::Relaxed),
        file_syncs_by_component,
        dir_syncs_by_component,
    };
    (result, counts)
}

#[inline]
pub(crate) fn record_file_sync(component: FsyncComponent, full_barrier: bool) {
    crate::store::count_work(|work| {
        work.fsync_file_calls = work.fsync_file_calls.saturating_add(1);
        if full_barrier {
            work.fsync_full_barriers = work.fsync_full_barriers.saturating_add(1);
        }
    });
    if ACTIVE_FSYNC_SCOPES.load(Ordering::Relaxed) == 0 {
        return;
    }
    CURRENT_FSYNC_SCOPE.with_borrow(|slot| {
        if let Some(scope) = slot.as_ref() {
            scope.file_syncs.fetch_add(1, Ordering::Relaxed);
            scope.file_by_component[component.index()].fetch_add(1, Ordering::Relaxed);
            if full_barrier {
                scope.full_barriers.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
}

#[inline]
pub(crate) fn record_dir_sync(component: FsyncComponent, full_barrier: bool) {
    crate::store::count_work(|work| {
        work.fsync_dir_calls = work.fsync_dir_calls.saturating_add(1);
        if full_barrier {
            work.fsync_full_barriers = work.fsync_full_barriers.saturating_add(1);
        }
    });
    if ACTIVE_FSYNC_SCOPES.load(Ordering::Relaxed) == 0 {
        return;
    }
    CURRENT_FSYNC_SCOPE.with_borrow(|slot| {
        if let Some(scope) = slot.as_ref() {
            scope.dir_syncs.fetch_add(1, Ordering::Relaxed);
            scope.dir_by_component[component.index()].fetch_add(1, Ordering::Relaxed);
            if full_barrier {
                scope.full_barriers.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
}

#[cfg(unix)]
#[inline]
pub(crate) fn record_settle_barrier(full_barrier: bool) {
    crate::store::count_work(|work| {
        if full_barrier {
            work.fsync_full_barriers = work.fsync_full_barriers.saturating_add(1);
        }
    });
    if ACTIVE_FSYNC_SCOPES.load(Ordering::Relaxed) == 0 {
        return;
    }
    CURRENT_FSYNC_SCOPE.with_borrow(|slot| {
        if let Some(scope) = slot.as_ref() {
            scope.settle_barriers.fetch_add(1, Ordering::Relaxed);
            if full_barrier {
                scope.full_barriers.fetch_add(1, Ordering::Relaxed);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, value: Option<&str>) -> Entry {
        Entry {
            section: b"core".as_slice().into(),
            subsection: None,
            name: name.as_bytes().to_ascii_lowercase(),
            value: value.map(|v| v.as_bytes().to_vec()),
        }
    }

    #[test]
    fn default_policy_matches_committed_minus_loose_object() {
        let policy = FsyncPolicy::default();
        assert_eq!(policy.method, FsyncMethod::Fsync);
        assert!(!policy.should_sync(FsyncComponent::LooseObject));
        assert!(policy.should_sync(FsyncComponent::Pack));
        assert!(policy.should_sync(FsyncComponent::PackMetadata));
        assert!(policy.should_sync(FsyncComponent::CommitGraph));
        assert!(policy.should_sync(FsyncComponent::DerivedMetadata));
        assert!(!policy.should_sync(FsyncComponent::Index));
        assert!(!policy.should_sync(FsyncComponent::Reference));
        assert!(!policy.should_sync(FsyncComponent::Worktree));
        assert_eq!(
            FsyncPolicy::parse_components(b"committed,-loose-object").ok(),
            Some(FsyncComponents::DEFAULT)
        );
    }

    #[test]
    fn parses_tokens_case_insensitively_with_last_wins_and_negation() {
        assert_eq!(
            FsyncPolicy::parse_components(b"NONE").ok(),
            Some(FsyncComponents::EMPTY)
        );
        assert_eq!(
            FsyncPolicy::parse_components(b"ALL,-LOOSE-OBJECT,-Worktree").ok(),
            Some(
                FsyncComponents::ALL
                    .difference(FsyncComponents::LOOSE_OBJECT)
                    .difference(FsyncComponents::WORKTREE)
            )
        );
        assert_eq!(
            FsyncPolicy::parse_components(b"none,index,reference,-index").ok(),
            Some(FsyncComponents::REFERENCE)
        );
        assert_eq!(
            FsyncPolicy::parse_components(b"none,objects").ok(),
            Some(FsyncComponents::OBJECTS)
        );
        assert_eq!(
            FsyncPolicy::parse_components(b"none,added").ok(),
            Some(FsyncComponents::ADDED)
        );
        assert_eq!(
            FsyncPolicy::parse_components(b"none,derived-metadata").ok(),
            Some(FsyncComponents::DERIVED_METADATA_GROUP)
        );
        assert_eq!(
            FsyncPolicy::parse_components(b"none,multi-pack-index").ok(),
            Some(FsyncComponents::PACK_METADATA)
        );
        assert_eq!(
            FsyncPolicy::parse_components(b"none,bitmap").ok(),
            Some(FsyncComponents::PACK_METADATA)
        );
        assert_eq!(
            FsyncPolicy::parse_components(b"all,default").ok(),
            Some(FsyncComponents::DEFAULT)
        );
        assert_eq!(
            FsyncPolicy::parse_components(b"").ok(),
            Some(FsyncComponents::DEFAULT)
        );
        assert_eq!(
            FsyncPolicy::parse_components(b"none,-all,pack,,commit-graph").ok(),
            Some(FsyncComponents::PACK.union(FsyncComponents::COMMIT_GRAPH))
        );
    }

    #[test]
    fn rejects_invalid_components_and_methods() {
        for bad in [
            b"bogus".as_slice(),
            b"-bogus",
            b"-none",
            b"-default",
            b"-",
            b"loose-object,unknown",
            b" loose-object ",
        ] {
            assert!(
                FsyncPolicy::parse_components(bad).is_err(),
                "expected error for {:?}",
                String::from_utf8_lossy(bad)
            );
        }
        for bad in [b"".as_slice(), b"bogus", b"sync", b"writeout"] {
            assert!(
                FsyncPolicy::parse_method(bad).is_err(),
                "expected error for {:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn deprecated_fsync_object_files_and_precedence() {
        let p = FsyncPolicy::resolve_entries(&[entry("fsyncObjectFiles", Some("true"))]);
        assert_eq!(
            p.ok(),
            Some(FsyncPolicy {
                components: FsyncComponents::DEFAULT.union(FsyncComponents::LOOSE_OBJECT),
                method: FsyncMethod::Fsync,
            })
        );

        let p = FsyncPolicy::resolve_entries(&[entry("fsyncObjectFiles", None)]);
        assert_eq!(
            p.ok(),
            Some(FsyncPolicy {
                components: FsyncComponents::DEFAULT.union(FsyncComponents::LOOSE_OBJECT),
                method: FsyncMethod::Fsync,
            })
        );

        let p = FsyncPolicy::resolve_entries(&[entry("fsyncObjectFiles", Some("batch"))]);
        assert_eq!(
            p.ok(),
            Some(FsyncPolicy {
                components: FsyncComponents::DEFAULT.union(FsyncComponents::LOOSE_OBJECT),
                method: FsyncMethod::Batch,
            })
        );

        // core.fsyncMethod overrides core.fsyncObjectFiles=batch's implicit method.
        let p = FsyncPolicy::resolve_entries(&[
            entry("fsyncObjectFiles", Some("batch")),
            entry("fsyncMethod", Some("full")),
        ]);
        assert_eq!(
            p.ok(),
            Some(FsyncPolicy {
                components: FsyncComponents::DEFAULT.union(FsyncComponents::LOOSE_OBJECT),
                method: FsyncMethod::Full,
            })
        );

        // core.fsync overrides core.fsyncObjectFiles regardless of order.
        let p = FsyncPolicy::resolve_entries(&[
            entry("fsyncObjectFiles", Some("true")),
            entry("fsync", Some("none")),
        ]);
        assert_eq!(p.ok(), Some(FsyncPolicy::none()));

        let p = FsyncPolicy::resolve_entries(&[
            entry("fsync", Some("none")),
            entry("fsyncObjectFiles", Some("true")),
        ]);
        assert_eq!(p.ok(), Some(FsyncPolicy::none()));

        // Multi-entry core.fsync accumulation & empty reset.
        let p = FsyncPolicy::resolve_entries(&[
            entry("fsync", Some("all")),
            entry("fsync", Some("-loose-object")),
        ]);
        assert_eq!(
            p.ok(),
            Some(FsyncPolicy {
                components: FsyncComponents::ALL.difference(FsyncComponents::LOOSE_OBJECT),
                method: FsyncMethod::Fsync,
            })
        );
        let p =
            FsyncPolicy::resolve_entries(&[entry("fsync", Some("all")), entry("fsync", Some(""))]);
        assert_eq!(p.ok(), Some(FsyncPolicy::default()));

        // Valueless core.fsync and core.fsyncMethod fail closed.
        assert!(FsyncPolicy::resolve_entries(&[entry("fsync", None)]).is_err());
        assert!(FsyncPolicy::resolve_entries(&[entry("fsyncMethod", None)]).is_err());
        assert!(FsyncPolicy::resolve_entries(&[entry("fsyncObjectFiles", Some("bogus"))]).is_err());
    }
}
