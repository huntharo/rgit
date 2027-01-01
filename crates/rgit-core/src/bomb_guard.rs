//! Default-on 3-layer guard against tree-expansion (DAG) and write-size (zlib) bombs.
//!
//! 1. **Logical-entry cap (`rgit.bombGuardMaxEntries`, default 4,000,000)**:
//!    [`DagTracker`] tracks visited tree OIDs with zero extra tree reads on normal
//!    non-DAG repositories. On repeated tree OIDs (shared subtree / DAG fanout),
//!    it runs an iterative post-order memoized `O(unique_trees)` saturating count
//!    with immediate early exit, refusing `10^10`-entry DAG bombs in milliseconds
//!    before allocating or walking the expanded tree.
//! 2. **Write-byte cap (`rgit.bombGuardMaxWriteBytes`, default 32 GiB) & free-space
//!    preflight (`rgit.bombGuardCheckFreeSpace`, default `true`)**:
//!    Before creating the first file on checkout, clone, reset, restore, read-tree,
//!    checkout-index, or archive, deduplicated header-only ODB lookups project the
//!    total uncompressed write size (zero blob inflation) and refuse when it exceeds
//!    usable destination free disk space or the configured write-byte cap.
//! 3. **In-process backstop (`rgit.bombGuardMemoryLimit` + live streaming ceilings)**:
//!    Live atomic byte/entry counters inside walkers and writers plus an optional
//!    Linux `RLIMIT_AS` ceiling (auto-derived from the process's current cgroup
//!    hierarchy and host RAM in the CLI binary) ensure even a bad estimate or
//!    unsafe override stops cleanly in-process rather than invoking the OOM killer.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rgit_kernel::oid::{HashKind, ObjectKind as KernelObjectKind, Oid};
use rgit_kernel::tree::TreeMode;

use crate::inspection::decode_tree;
use crate::store::config::{self, Entry};
use crate::store::odb::{ObjectDatabase, ReadSession};
use crate::{Error, ObjectId, ObjectKind, Repository};

/// Default logical tree-entry cap (matches `TREE_ENTRY_LIMIT`).
pub const DEFAULT_MAX_LOGICAL_ENTRIES: u64 = 4_000_000;

/// Default projected/written byte cap (32 GiB).
pub const DEFAULT_MAX_WRITE_BYTES: u64 = 32 * 1024 * 1024 * 1024;

/// Minimum supported nonzero `rgit.bombGuardMemoryLimit` (16 MiB).
pub const MIN_EXPLICIT_MEMORY_LIMIT: u64 = 16 * 1024 * 1024;

/// Maximum safety reserve subtracted from destination free space (64 MiB).
const MAX_FREE_SPACE_RESERVE: u64 = 64 * 1024 * 1024;

/// Which bomb-guard protection limit was tripped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BombGuardLimit {
    /// Logical expanded tree-entry count exceeded `rgit.bombGuardMaxEntries`.
    LogicalEntries,
    /// Projected or streamed write bytes exceeded `rgit.bombGuardMaxWriteBytes`.
    WriteBytes,
    /// Projected write bytes exceeded usable destination filesystem free space.
    FreeSpace,
    /// In-process streaming or memory/allocation backstop tripped.
    ProcessBackstop,
}

/// Typed bomb-guard refusal naming the limit hit, the observed/estimated value,
/// and the explicit override (ordinary numeric cap or unsafe bypass).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BombGuardError {
    pub operation: &'static str,
    pub limit_kind: BombGuardLimit,
    pub limit: u64,
    pub observed: u64,
    /// True when `observed` is a lower bound (early exit or saturating overflow).
    pub saturated: bool,
}

impl BombGuardError {
    pub const fn new(
        operation: &'static str,
        limit_kind: BombGuardLimit,
        limit: u64,
        observed: u64,
        saturated: bool,
    ) -> Self {
        Self {
            operation,
            limit_kind,
            limit,
            observed,
            saturated,
        }
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{bytes} bytes ({:.2} GiB)", value / GIB)
    } else if value >= MIB {
        format!("{bytes} bytes ({:.2} MiB)", value / MIB)
    } else if value >= KIB {
        format!("{bytes} bytes ({:.2} KiB)", value / KIB)
    } else {
        format!("{bytes} bytes")
    }
}

impl fmt::Display for BombGuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let qualifier = if self.saturated { "at least " } else { "" };
        match self.limit_kind {
            BombGuardLimit::LogicalEntries => write!(
                f,
                "bomb guard refused {}: logical tree entries ({qualifier}{}) exceed limit ({}); \
                 raise with --bomb-guard-max-entries=<n> or -c rgit.bombGuardMaxEntries=<n>, \
                 or bypass (UNSAFE) with --unsafe-disable-bomb-guard or -c rgit.bombGuard=false",
                self.operation, self.observed, self.limit
            ),
            BombGuardLimit::WriteBytes => write!(
                f,
                "bomb guard refused {}: projected write size ({qualifier}{}) exceeds limit ({}); \
                 raise with --bomb-guard-max-write-bytes=<size> or -c rgit.bombGuardMaxWriteBytes=<size>, \
                 or bypass (UNSAFE) with --unsafe-disable-bomb-guard or -c rgit.bombGuard=false",
                self.operation,
                format_bytes(self.observed),
                format_bytes(self.limit),
            ),
            BombGuardLimit::FreeSpace => write!(
                f,
                "bomb guard refused {}: projected write size ({qualifier}{}) exceeds usable destination free space ({} usable after headroom reserve); \
                 free disk space, or bypass (UNSAFE) with --unsafe-disable-bomb-guard or -c rgit.bombGuardCheckFreeSpace=false",
                self.operation,
                format_bytes(self.observed),
                format_bytes(self.limit),
            ),
            BombGuardLimit::ProcessBackstop => write!(
                f,
                "bomb guard process backstop stopped {}: observed ({qualifier}{}) exceeded in-process ceiling ({}); \
                 inspect the repository before retrying or adjust -c rgit.bombGuardMemoryLimit=<size> (UNSAFE)",
                self.operation,
                format_bytes(self.observed),
                format_bytes(self.limit),
            ),
        }
    }
}

impl std::error::Error for BombGuardError {}

/// Effective bomb-guard policy resolved from defaults, external/global config,
/// repository/worktree config, and CLI `-c` overrides / flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BombGuardPolicy {
    /// Master switch (`rgit.bombGuard`, default `true`).
    pub enabled: bool,
    /// Logical tree-entry cap (`rgit.bombGuardMaxEntries`, default 4,000,000; 0 = unlimited).
    pub max_entries: u64,
    /// Projected/written byte cap (`rgit.bombGuardMaxWriteBytes`, default 32 GiB; 0 = unlimited).
    pub max_write_bytes: u64,
    /// Check destination free disk space (`rgit.bombGuardCheckFreeSpace`, default `true`).
    pub check_free_space: bool,
    /// Optional explicit Linux `RLIMIT_AS` memory limit (`rgit.bombGuardMemoryLimit`; `Some(0)` disables auto rlimit).
    pub memory_limit: Option<u64>,
}

impl Default for BombGuardPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_entries: DEFAULT_MAX_LOGICAL_ENTRIES,
            max_write_bytes: DEFAULT_MAX_WRITE_BYTES,
            check_free_space: true,
            memory_limit: None,
        }
    }
}

/// External (system/global/env) `rgit.bombGuard*` config entries supplied by the CLI.
#[derive(Clone, Debug, Default)]
pub struct ExternalBombGuardConfig {
    pub pre_repo: Vec<Entry>,
    pub env_command: Vec<Entry>,
}

thread_local! {
    static EXTERNAL_CONFIG: RefCell<Option<Arc<ExternalBombGuardConfig>>> =
        const { RefCell::new(None) };
}

/// Run `operation` with external (system/global/env) bomb-guard config entries active.
pub fn with_external_bomb_guard_config<T>(
    pre_repo: Vec<Entry>,
    env_command: Vec<Entry>,
    operation: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Arc<ExternalBombGuardConfig>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            EXTERNAL_CONFIG.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }
    let next = if pre_repo.is_empty() && env_command.is_empty() {
        None
    } else {
        Some(Arc::new(ExternalBombGuardConfig {
            pre_repo,
            env_command,
        }))
    };
    let previous = EXTERNAL_CONFIG.with(|slot| slot.replace(next));
    let _restore = Restore(previous);
    operation()
}

/// Returns `true` if `entry` is a `rgit.bombGuard*` configuration key.
pub fn is_bomb_guard_config_entry(entry: &Entry) -> bool {
    entry.section.as_ref() == b"rgit"
        && entry.subsection.is_none()
        && matches!(
            entry.name.as_slice(),
            b"bombguard"
                | b"bombguardmaxentries"
                | b"bombguardmaxwritebytes"
                | b"bombguardcheckfreespace"
                | b"bombguardmemorylimit"
        )
}

fn parse_non_negative_u64(entry: &Entry, key: &'static str) -> Result<u64, Error> {
    let raw = entry
        .value
        .as_deref()
        .ok_or(Error::UnsupportedCapability(key))?;
    let parsed = config::integer(raw).ok_or(Error::UnsupportedCapability(key))?;
    u64::try_from(parsed).map_err(|_| Error::UnsupportedCapability(key))
}

impl BombGuardPolicy {
    /// Apply a sequence of config entries in ascending precedence order.
    pub fn apply_entries<'a>(
        &mut self,
        entries: impl IntoIterator<Item = &'a Entry>,
    ) -> Result<(), Error> {
        for entry in entries {
            if entry.section.as_ref() != b"rgit" || entry.subsection.is_some() {
                continue;
            }
            match entry.name.as_slice() {
                b"bombguard" => {
                    self.enabled = config::boolean(entry)?;
                }
                b"bombguardmaxentries" => {
                    self.max_entries =
                        parse_non_negative_u64(entry, "invalid rgit.bombGuardMaxEntries")?;
                }
                b"bombguardmaxwritebytes" => {
                    self.max_write_bytes =
                        parse_non_negative_u64(entry, "invalid rgit.bombGuardMaxWriteBytes")?;
                }
                b"bombguardcheckfreespace" => {
                    self.check_free_space = config::boolean(entry)?;
                }
                b"bombguardmemorylimit" => {
                    let limit = parse_non_negative_u64(entry, "invalid rgit.bombGuardMemoryLimit")?;
                    if limit > 0 && limit < MIN_EXPLICIT_MEMORY_LIMIT {
                        return Err(Error::UnsupportedCapability(
                            "rgit.bombGuardMemoryLimit must be 0 or at least 16 MiB",
                        ));
                    }
                    self.memory_limit = Some(limit);
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Resolve effective policy from defaults + external config + repository/worktree
    /// config + active CLI `-c` overrides.
    pub(crate) fn from_store(store: &crate::store::Repository) -> Result<Self, Error> {
        let mut policy = Self::default();
        let external = EXTERNAL_CONFIG.with_borrow(Clone::clone);
        if let Some(ext) = external.as_deref() {
            policy.apply_entries(&ext.pre_repo)?;
        }
        policy.apply_entries(store.config().entries())?;
        if let Some(worktree) = store.worktree_config() {
            policy.apply_entries(worktree.entries())?;
        }
        if let Some(ext) = external.as_deref() {
            policy.apply_entries(&ext.env_command)?;
        }
        if let Some(overrides) = crate::config_overrides() {
            policy.apply_entries(overrides.entries())?;
        }
        Ok(policy)
    }

    /// Resolve effective policy for a [`Repository`].
    pub fn for_repo(repo: &Repository) -> Result<Self, Error> {
        Self::from_store(&repo.inner)
    }

    /// Resolve effective policy without a repository (external config + CLI `-c` overrides).
    pub fn resolve_without_repo(extra_entries: &[Entry]) -> Result<Self, Error> {
        let mut policy = Self::default();
        let external = EXTERNAL_CONFIG.with_borrow(Clone::clone);
        if let Some(ext) = external.as_deref() {
            policy.apply_entries(&ext.pre_repo)?;
            policy.apply_entries(&ext.env_command)?;
        }
        policy.apply_entries(extra_entries)?;
        if let Some(overrides) = crate::config_overrides() {
            policy.apply_entries(overrides.entries())?;
        }
        Ok(policy)
    }

    /// Effective logical entry cap (`None` when disabled or set to 0).
    pub const fn entry_cap(&self) -> Option<u64> {
        if self.enabled && self.max_entries > 0 {
            Some(self.max_entries)
        } else {
            None
        }
    }

    /// Effective write-byte cap (`None` when disabled or set to 0).
    pub const fn write_byte_cap(&self) -> Option<u64> {
        if self.enabled && self.max_write_bytes > 0 {
            Some(self.max_write_bytes)
        } else {
            None
        }
    }

    /// Whether destination free-space checking is active.
    pub const fn enforces_free_space(&self) -> bool {
        self.enabled && self.check_free_space
    }

    /// Usable destination bytes after reserving a small headroom margin.
    pub const fn usable_free_space(available: u64) -> u64 {
        let reserve = if available / 16 < MAX_FREE_SPACE_RESERVE {
            available / 16
        } else {
            MAX_FREE_SPACE_RESERVE
        };
        available.saturating_sub(reserve)
    }

    /// Check projected write bytes against usable destination free space and `max_write_bytes`.
    pub fn check_write_budget(
        &self,
        operation: &'static str,
        projected_bytes: u64,
        saturated: bool,
        available_space: Option<u64>,
    ) -> Result<(), Error> {
        if !self.enabled {
            return Ok(());
        }
        if self.check_free_space
            && let Some(available) = available_space
        {
            let usable = Self::usable_free_space(available);
            if saturated || (projected_bytes > 0 && projected_bytes > usable) {
                return Err(Error::BombGuard(Box::new(BombGuardError::new(
                    operation,
                    BombGuardLimit::FreeSpace,
                    usable,
                    projected_bytes,
                    saturated,
                ))));
            }
        }
        if let Some(cap) = self.write_byte_cap()
            && (saturated || projected_bytes > cap)
        {
            return Err(Error::BombGuard(Box::new(BombGuardError::new(
                operation,
                BombGuardLimit::WriteBytes,
                cap,
                projected_bytes,
                saturated,
            ))));
        }
        Ok(())
    }
}

fn backstop_alloc_error(operation: &'static str, current: u64, requested: u64) -> Error {
    Error::BombGuard(Box::new(BombGuardError::new(
        operation,
        BombGuardLimit::ProcessBackstop,
        current,
        current.saturating_add(requested),
        true,
    )))
}

/// Reserve capacity for `additional` items in `vec`, turning allocation failure
/// (including `RLIMIT_AS` exhaustion) into a typed [`BombGuardError`] instead of
/// aborting or invoking the OOM killer.
#[inline]
pub(crate) fn try_reserve_entries<T>(
    vec: &mut Vec<T>,
    additional: usize,
    operation: &'static str,
) -> Result<(), Error> {
    vec.try_reserve(additional).map_err(|_| {
        let current = (vec.capacity().saturating_mul(std::mem::size_of::<T>())) as u64;
        let requested = (additional.saturating_mul(std::mem::size_of::<T>())) as u64;
        backstop_alloc_error(operation, current, requested)
    })
}

#[inline]
fn try_reserve_map<K: Eq + std::hash::Hash, V>(
    map: &mut HashMap<K, V>,
    additional: usize,
    operation: &'static str,
) -> Result<(), Error> {
    map.try_reserve(additional).map_err(|_| {
        let elem = std::mem::size_of::<(K, V)>() as u64;
        backstop_alloc_error(
            operation,
            (map.capacity() as u64).saturating_mul(elem),
            (additional as u64).saturating_mul(elem),
        )
    })
}

#[inline]
fn try_reserve_set<T: Eq + std::hash::Hash>(
    set: &mut HashSet<T>,
    additional: usize,
    operation: &'static str,
) -> Result<(), Error> {
    set.try_reserve(additional).map_err(|_| {
        let elem = std::mem::size_of::<T>() as u64;
        backstop_alloc_error(
            operation,
            (set.capacity() as u64).saturating_mul(elem),
            (additional as u64).saturating_mul(elem),
        )
    })
}

fn decode_tree_entries_for_guard(
    data: &[u8],
    hash: HashKind,
    allow_duplicate_files: bool,
) -> Result<Vec<rgit_kernel::tree::TreeEntry<'_>>, Error> {
    match decode_tree(data, hash) {
        Err(Error::Kernel(rgit_kernel::KernelError::InvalidTreeOrder)) if allow_duplicate_files => {
            let mut rest = data;
            let mut records = Vec::new();
            while !rest.is_empty() {
                let (entry, tail) = rgit_kernel::tree::parse_entry(rest, hash)?;
                if let Some(prev) = records.last() {
                    let order = rgit_kernel::tree::compare(prev, &entry);
                    if order.is_gt() || (order.is_eq() && entry.mode == TreeMode::Tree) {
                        return Err(rgit_kernel::KernelError::InvalidTreeOrder.into());
                    }
                }
                try_reserve_entries(&mut records, 1, "diff-tree")?;
                records.push(entry);
                rest = tail;
            }
            Ok(records)
        }
        other => other,
    }
}

/// Layer 1: Zero-overhead-on-normal-repos DAG-memoized logical-entry guard.
///
/// While every visited tree OID is unique, `on_tree_edge` does a single hash
/// set insert (zero extra tree reads). On repeated tree OIDs (DAG sharing /
/// exponential fanout), it runs an iterative post-order memoized
/// `O(unique_trees)` saturating count with immediate early exit.
pub(crate) struct DagTracker {
    policy: BombGuardPolicy,
    operation: &'static str,
    seen_trees: HashSet<ObjectId>,
    memo: HashMap<ObjectId, u64>,
    visited_entries: u64,
    dup_hits: usize,
    root_checked: bool,
    #[cfg(test)]
    dag_reads: usize,
}

impl DagTracker {
    pub(crate) fn new(policy: BombGuardPolicy, operation: &'static str) -> Self {
        Self {
            policy,
            operation,
            seen_trees: HashSet::new(),
            memo: HashMap::new(),
            visited_entries: 0,
            dup_hits: 0,
            root_checked: false,
            #[cfg(test)]
            dag_reads: 0,
        }
    }

    #[cfg(test)]
    pub(crate) const fn dag_reads(&self) -> usize {
        self.dag_reads
    }

    /// Charge `n` materialized/visited logical entries during traversal.
    #[inline]
    pub(crate) fn charge_entries(&mut self, n: u64) -> Result<(), Error> {
        let (next, overflow) = self.visited_entries.overflowing_add(n);
        self.visited_entries = if overflow { u64::MAX } else { next };
        if let Some(cap) = self.policy.entry_cap()
            && (overflow || self.visited_entries > cap)
        {
            return Err(Error::BombGuard(Box::new(BombGuardError::new(
                self.operation,
                BombGuardLimit::LogicalEntries,
                cap,
                self.visited_entries,
                overflow,
            ))));
        }
        Ok(())
    }

    /// Record an actual tree descent `child_tree` reachable from `root`.
    ///
    /// Pass `allow_root_preflight = true` only for unpruned whole-tree walks;
    /// path-limited, cache-tree-pruned, and sparse walks pass `false` so
    /// unrelated subtrees outside the selected/changed set are never scanned.
    pub(crate) fn on_tree_edge<F>(
        &mut self,
        root: ObjectId,
        child_tree: ObjectId,
        hash: HashKind,
        allow_root_preflight: bool,
        read_tree: &mut F,
    ) -> Result<(), Error>
    where
        F: FnMut(ObjectId) -> Result<Vec<u8>, Error>,
    {
        self.on_tree_edge_with_options(
            root,
            child_tree,
            hash,
            allow_root_preflight,
            false,
            read_tree,
        )
    }

    /// Variant of [`Self::on_tree_edge`] supporting diff-tree's duplicate-file
    /// listing decoder semantics.
    pub(crate) fn on_tree_edge_with_options<F>(
        &mut self,
        root: ObjectId,
        child_tree: ObjectId,
        hash: HashKind,
        allow_root_preflight: bool,
        allow_duplicate_files: bool,
        read_tree: &mut F,
    ) -> Result<(), Error>
    where
        F: FnMut(ObjectId) -> Result<Vec<u8>, Error>,
    {
        let Some(cap) = self.policy.entry_cap() else {
            return Ok(());
        };
        if !self.seen_trees.contains(&child_tree) {
            try_reserve_set(&mut self.seen_trees, 1, self.operation)?;
            self.seen_trees.insert(child_tree);
            return Ok(());
        }
        self.dup_hits += 1;
        let sub = self.count_subtree(child_tree, cap, hash, allow_duplicate_files, read_tree)?;
        if allow_root_preflight
            && !self.root_checked
            && (self.dup_hits >= 16
                || sub >= 1024
                || self.visited_entries.saturating_add(sub) > cap)
        {
            self.root_checked = true;
            let root_total =
                self.count_subtree(root, cap, hash, allow_duplicate_files, read_tree)?;
            if root_total > cap {
                return Err(Error::BombGuard(Box::new(BombGuardError::new(
                    self.operation,
                    BombGuardLimit::LogicalEntries,
                    cap,
                    root_total,
                    true,
                ))));
            }
        }
        Ok(())
    }

    /// Explicitly preflight an entire tree root in `O(unique_trees)` time and
    /// memory using iterative post-order memoization with early exit on `cap`.
    #[cfg(test)]
    pub(crate) fn preflight_root<F>(
        &mut self,
        root: ObjectId,
        hash: HashKind,
        read_tree: &mut F,
    ) -> Result<u64, Error>
    where
        F: FnMut(ObjectId) -> Result<Vec<u8>, Error>,
    {
        let Some(cap) = self.policy.entry_cap() else {
            return Ok(0);
        };
        self.root_checked = true;
        self.count_subtree(root, cap, hash, false, read_tree)
    }

    /// Iterative post-order DAG logical-entry counter consulting `self.memo`
    /// directly (zero full-map copies across calls) with fallible allocation
    /// and immediate early exit when `count > cap`.
    fn count_subtree<F>(
        &mut self,
        start: ObjectId,
        cap: u64,
        hash: HashKind,
        allow_duplicate_files: bool,
        read_tree: &mut F,
    ) -> Result<u64, Error>
    where
        F: FnMut(ObjectId) -> Result<Vec<u8>, Error>,
    {
        if let Some(&cached) = self.memo.get(&start) {
            if cached > cap {
                return Err(Error::BombGuard(Box::new(BombGuardError::new(
                    self.operation,
                    BombGuardLimit::LogicalEntries,
                    cap,
                    cached,
                    true,
                ))));
            }
            return Ok(cached);
        }

        struct Frame {
            id: ObjectId,
            /// Unique child trees paired with their multiplicity in this tree.
            children: Vec<(ObjectId, u64)>,
            cursor: usize,
            total: u64,
        }

        let op = self.operation;
        let mut visiting: HashSet<ObjectId> = HashSet::new();
        let mut stack: Vec<Frame> = Vec::new();

        let mut push_tree = |id: ObjectId,
                             visiting: &mut HashSet<ObjectId>,
                             stack: &mut Vec<Frame>,
                             #[cfg(test)] dag_reads: &mut usize|
         -> Result<(), Error> {
            try_reserve_set(visiting, 1, op)?;
            visiting.insert(id);
            #[cfg(test)]
            {
                *dag_reads += 1;
            }
            let data = read_tree(id)?;
            let decoded = decode_tree_entries_for_guard(&data, hash, allow_duplicate_files)?;
            let mut leaves: u64 = 0;
            let mut child_counts: HashMap<ObjectId, u64> = HashMap::new();
            let mut child_order: Vec<ObjectId> = Vec::new();
            for entry in decoded {
                if entry.mode == TreeMode::Tree {
                    let child_id = ObjectId::from(entry.oid);
                    if let Some(slot) = child_counts.get_mut(&child_id) {
                        *slot = slot.saturating_add(1);
                    } else {
                        try_reserve_map(&mut child_counts, 1, op)?;
                        try_reserve_entries(&mut child_order, 1, op)?;
                        child_counts.insert(child_id, 1);
                        child_order.push(child_id);
                    }
                } else {
                    leaves = leaves.saturating_add(1);
                }
            }
            let direct_trees: u64 = child_counts
                .values()
                .copied()
                .fold(0u64, u64::saturating_add);
            let base = leaves.saturating_add(direct_trees);
            if base > cap {
                return Err(Error::BombGuard(Box::new(BombGuardError::new(
                    op,
                    BombGuardLimit::LogicalEntries,
                    cap,
                    base,
                    true,
                ))));
            }
            let mut children = Vec::new();
            try_reserve_entries(&mut children, child_order.len(), op)?;
            for cid in child_order {
                children.push((cid, child_counts[&cid]));
            }
            try_reserve_entries(stack, 1, op)?;
            stack.push(Frame {
                id,
                children,
                cursor: 0,
                total: base,
            });
            Ok(())
        };

        push_tree(
            start,
            &mut visiting,
            &mut stack,
            #[cfg(test)]
            &mut self.dag_reads,
        )?;

        while let Some(frame) = stack.last_mut() {
            if frame.cursor < frame.children.len() {
                let (child_id, multiplicity) = frame.children[frame.cursor];
                if let Some(&child_total) = self.memo.get(&child_id) {
                    frame.cursor += 1;
                    let (contrib, ov1) = child_total.overflowing_mul(multiplicity);
                    let (next, ov2) = frame.total.overflowing_add(contrib);
                    let observed = if ov1 || ov2 { u64::MAX } else { next };
                    frame.total = observed;
                    if ov1 || ov2 || observed > cap {
                        return Err(Error::BombGuard(Box::new(BombGuardError::new(
                            op,
                            BombGuardLimit::LogicalEntries,
                            cap,
                            observed,
                            true,
                        ))));
                    }
                } else if visiting.contains(&child_id) {
                    // Cycle in tree objects -> unbounded expansion.
                    return Err(Error::BombGuard(Box::new(BombGuardError::new(
                        op,
                        BombGuardLimit::LogicalEntries,
                        cap,
                        u64::MAX,
                        true,
                    ))));
                } else {
                    push_tree(
                        child_id,
                        &mut visiting,
                        &mut stack,
                        #[cfg(test)]
                        &mut self.dag_reads,
                    )?;
                }
            } else {
                let Some(finished) = stack.pop() else {
                    break;
                };
                visiting.remove(&finished.id);
                try_reserve_map(&mut self.memo, 1, op)?;
                self.memo.insert(finished.id, finished.total);
            }
        }

        Ok(self.memo.get(&start).copied().unwrap_or(0))
    }
}

/// Layer 2: Project total uncompressed checkout/write bytes from deduplicated
/// header-only ODB lookups (ZERO blob decompression) and check against usable
/// destination free disk space and `rgit.bombGuardMaxWriteBytes`.
pub(crate) fn preflight_odb_write_bytes(
    policy: BombGuardPolicy,
    operation: &'static str,
    oids: impl IntoIterator<Item = Oid>,
    known_sizes: &HashMap<ObjectId, u64>,
    reader: &mut ReadSession<&ObjectDatabase>,
    available_space: Option<u64>,
) -> Result<u64, Error> {
    if !policy.enabled || (policy.write_byte_cap().is_none() && !policy.check_free_space) {
        return Ok(0);
    }
    let mut counts: HashMap<ObjectId, u64> = HashMap::new();
    for oid in oids {
        let id = ObjectId::from(oid);
        if let Some(slot) = counts.get_mut(&id) {
            *slot = slot.saturating_add(1);
        } else {
            try_reserve_map(&mut counts, 1, operation)?;
            counts.insert(id, 1);
        }
    }
    if counts.is_empty() {
        return Ok(0);
    }

    let mut projected: u64 = 0;
    let mut saturated = false;
    let mut to_lookup: Vec<(Oid, u64)> = Vec::new();
    for (id, mult) in counts {
        if let Some(&size) = known_sizes.get(&id) {
            let (prod, ov1) = size.overflowing_mul(mult);
            let (next, ov2) = projected.overflowing_add(prod);
            if ov1 || ov2 {
                projected = u64::MAX;
                saturated = true;
            } else {
                projected = next;
            }
        } else {
            try_reserve_entries(&mut to_lookup, 1, operation)?;
            to_lookup.push((id.oid(), mult));
        }
    }

    if !saturated && !to_lookup.is_empty() {
        let mut lookup_oids: Vec<Oid> = Vec::new();
        try_reserve_entries(&mut lookup_oids, to_lookup.len(), operation)?;
        lookup_oids.extend(to_lookup.iter().map(|&(oid, _)| oid));
        let headers = reader
            .read_headers_batch(&lookup_oids)
            .map_err(|err| Error::Other(Box::new(err)))?;
        for ((_, mult), header) in to_lookup.into_iter().zip(headers) {
            if let Some((KernelObjectKind::Blob, size)) = header {
                let (prod, ov1) = size.overflowing_mul(mult);
                let (next, ov2) = projected.overflowing_add(prod);
                if ov1 || ov2 {
                    projected = u64::MAX;
                    saturated = true;
                    break;
                }
                projected = next;
            }
        }
    }

    policy.check_write_budget(operation, projected, saturated, available_space)?;
    Ok(projected)
}

/// Layer 2 helper for `InspectionObjects` callers (`checkout-index`, `archive`).
pub(crate) fn preflight_inspection_write_bytes(
    policy: BombGuardPolicy,
    operation: &'static str,
    oids: impl IntoIterator<Item = ObjectId>,
    objects: &mut crate::inspection::InspectionObjects,
    available_space: Option<u64>,
) -> Result<u64, Error> {
    if !policy.enabled || (policy.write_byte_cap().is_none() && !policy.check_free_space) {
        return Ok(0);
    }
    let mut counts: HashMap<ObjectId, u64> = HashMap::new();
    for id in oids {
        if let Some(slot) = counts.get_mut(&id) {
            *slot = slot.saturating_add(1);
        } else {
            try_reserve_map(&mut counts, 1, operation)?;
            counts.insert(id, 1);
        }
    }
    if counts.is_empty() {
        return Ok(0);
    }
    let mut unique: Vec<ObjectId> = Vec::new();
    try_reserve_entries(&mut unique, counts.len(), operation)?;
    unique.extend(counts.keys().copied());
    unique.sort_unstable();
    let mut headers = crate::inspection::IdMap::default();
    if unique.len() >= 64 {
        match objects.batch_headers(&unique, &mut headers) {
            Ok(()) | Err(Error::MissingObject(_)) => {}
            Err(error) => return Err(error),
        }
    }
    let mut projected: u64 = 0;
    let mut saturated = false;
    for (id, mult) in counts {
        let size = match headers.get(&id) {
            Some(&(ObjectKind::Blob, size)) => size,
            Some(_) => continue,
            None => match objects.header(id) {
                Ok((ObjectKind::Blob, size)) => size,
                Ok(_) | Err(Error::MissingObject(_)) => continue,
                Err(error) => return Err(error),
            },
        };
        let (prod, ov1) = size.overflowing_mul(mult);
        let (next, ov2) = projected.overflowing_add(prod);
        if ov1 || ov2 {
            projected = u64::MAX;
            saturated = true;
            break;
        }
        projected = next;
    }
    policy.check_write_budget(operation, projected, saturated, available_space)?;
    Ok(projected)
}

/// Layer 3: Live atomic streaming byte counter enforced during file/archive writes.
pub(crate) struct LiveWriteBudget {
    operation: &'static str,
    limit: Option<(BombGuardLimit, u64)>,
    written: AtomicU64,
}

impl LiveWriteBudget {
    pub(crate) fn new(
        policy: BombGuardPolicy,
        operation: &'static str,
        available_space: Option<u64>,
    ) -> Self {
        let limit = if !policy.enabled {
            None
        } else {
            let space_limit = if policy.check_free_space {
                available_space.map(|avail| {
                    (
                        BombGuardLimit::FreeSpace,
                        BombGuardPolicy::usable_free_space(avail),
                    )
                })
            } else {
                None
            };
            let cap_limit = policy
                .write_byte_cap()
                .map(|cap| (BombGuardLimit::WriteBytes, cap));
            match (space_limit, cap_limit) {
                (Some((k1, eff1)), Some((k2, eff2))) => {
                    if eff1 <= eff2 {
                        Some((k1, eff1))
                    } else {
                        Some((k2, eff2))
                    }
                }
                (Some((k, eff)), None) | (None, Some((k, eff))) => Some((k, eff)),
                (None, None) => None,
            }
        };
        Self {
            operation,
            limit,
            written: AtomicU64::new(0),
        }
    }

    #[inline]
    pub(crate) fn charge(&self, bytes: u64) -> Result<(), Error> {
        let Some((kind, ceiling)) = self.limit else {
            return Ok(());
        };
        if bytes == 0 {
            return Ok(());
        }
        let previous = self.written.fetch_add(bytes, Ordering::Relaxed);
        let (total, overflow) = previous.overflowing_add(bytes);
        let observed = if overflow { u64::MAX } else { total };
        if overflow || observed > ceiling {
            self.written.fetch_sub(bytes, Ordering::Relaxed);
            return Err(Error::BombGuard(Box::new(BombGuardError::new(
                self.operation,
                kind,
                ceiling,
                observed,
                overflow,
            ))));
        }
        Ok(())
    }

    /// Return reserved bytes that were not written (e.g. after a short write or EINTR).
    #[inline]
    pub(crate) fn refund(&self, bytes: u64) {
        if self.limit.is_some() && bytes > 0 {
            self.written.fetch_sub(bytes, Ordering::Relaxed);
        }
    }
}

/// Parse a CLI `-c key=value` pair and return the configured
/// `rgit.bombGuardMemoryLimit` value (in bytes) if `pair` sets that key.
pub fn parse_memory_limit_override(pair: &[u8]) -> Result<Option<u64>, Error> {
    let entry = crate::store::config_stack::pair(pair)?;
    if entry.section.as_ref() == b"rgit"
        && entry.subsection.is_none()
        && entry.name.as_slice() == b"bombguardmemorylimit"
    {
        let mut policy = BombGuardPolicy::default();
        policy.apply_entries(std::iter::once(&entry))?;
        return Ok(policy.memory_limit);
    }
    Ok(None)
}

/// Detect the effective RAM / cgroup memory ceiling for the current process on Linux (in bytes).
///
/// Parses `/proc/self/cgroup` to resolve the process's actual cgroup v2 and v1
/// memory hierarchy paths, walks every ancestor up to the cgroup mount root to
/// capture inherited limits, and takes the minimum with `/proc/meminfo` `MemTotal`.
#[cfg(target_os = "linux")]
pub fn detect_linux_memory_ceiling() -> Option<u64> {
    use std::path::{Path, PathBuf};

    let mut best: Option<u64> = None;
    let mut consider = |bytes: u64| {
        if bytes > 0 {
            best = Some(best.map_or(bytes, |cur| cur.min(bytes)));
        }
    };

    let read_limit_file = |path: &Path, is_v1: bool| -> Option<u64> {
        let text = std::fs::read_to_string(path).ok()?;
        let val = text.trim().parse::<u64>().ok()?;
        if is_v1 && val >= (1u64 << 60) {
            return None;
        }
        Some(val)
    };

    let mut walk_hierarchy = |mount: &Path, rel: &str, filename: &str, is_v1: bool| {
        let trimmed = rel.trim_start_matches('/');
        let mut current = if trimmed.is_empty() {
            mount.to_path_buf()
        } else {
            mount.join(trimmed)
        };
        loop {
            if let Some(val) = read_limit_file(&current.join(filename), is_v1) {
                consider(val);
            }
            if current == mount {
                break;
            }
            match current.parent() {
                Some(parent) if parent.starts_with(mount) => current = parent.to_path_buf(),
                _ => break,
            }
        }
    };

    let mut saw_v2 = false;
    let mut saw_v1 = false;
    if let Ok(cgroup_text) = std::fs::read_to_string("/proc/self/cgroup") {
        for line in cgroup_text.lines() {
            let mut parts = line.splitn(3, ':');
            let Some(hier) = parts.next() else { continue };
            let Some(controllers) = parts.next() else {
                continue;
            };
            let Some(rel) = parts.next() else { continue };
            if hier == "0" && controllers.is_empty() {
                saw_v2 = true;
                walk_hierarchy(Path::new("/sys/fs/cgroup"), rel, "memory.max", false);
            } else if controllers.split(',').any(|c| c == "memory") {
                saw_v1 = true;
                walk_hierarchy(
                    Path::new("/sys/fs/cgroup/memory"),
                    rel,
                    "memory.limit_in_bytes",
                    true,
                );
            }
        }
    }
    if !saw_v2 && let Some(val) = read_limit_file(Path::new("/sys/fs/cgroup/memory.max"), false) {
        consider(val);
    }
    if !saw_v1
        && let Some(val) = read_limit_file(
            Path::new("/sys/fs/cgroup/memory/memory.limit_in_bytes"),
            true,
        )
    {
        consider(val);
    }
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:")
                && let Some(kb_str) = rest.split_whitespace().next()
                && let Ok(kb) = kb_str.parse::<u64>()
            {
                consider(kb.saturating_mul(1024));
                break;
            }
        }
    }
    let _ = PathBuf::new();
    best
}

/// Layer 3 process backstop: install a Linux `RLIMIT_AS` ceiling so an
/// unbounded allocation (e.g., under `--unsafe-disable-bomb-guard` or a bad
/// estimate) fails in-process instead of invoking the OS OOM killer.
///
/// Only lowers the soft limit; never raises an existing parent limit.
/// Passing `explicit_limit == Some(0)` explicitly disables the rlimit backstop.
/// Positive explicit limits below [`MIN_EXPLICIT_MEMORY_LIMIT`] (16 MiB) are
/// rejected by [`BombGuardPolicy::apply_entries`].
#[cfg(target_os = "linux")]
pub fn apply_process_memory_backstop(explicit_limit: Option<u64>) -> Result<Option<u64>, Error> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    let target = match explicit_limit {
        Some(0) => return Ok(None),
        Some(bytes) if bytes < MIN_EXPLICIT_MEMORY_LIMIT => {
            return Err(Error::UnsupportedCapability(
                "rgit.bombGuardMemoryLimit must be 0 or at least 16 MiB",
            ));
        }
        Some(bytes) => bytes,
        None => {
            let Some(mem) = detect_linux_memory_ceiling() else {
                return Ok(None);
            };
            // 85% of effective cgroup/RAM ceiling keeps comfortable headroom
            // for normal multithreaded workloads while stopping runaway heap
            // growth before the kernel OOM killer triggers.
            (mem.saturating_mul(85) / 100).max(MIN_EXPLICIT_MEMORY_LIMIT)
        }
    };
    let current = getrlimit(Resource::As);
    let mut new_soft = target;
    if let Some(cur) = current.current {
        new_soft = new_soft.min(cur);
    }
    if let Some(max) = current.maximum {
        new_soft = new_soft.min(max);
    }
    let updated = Rlimit {
        current: Some(new_soft),
        maximum: current.maximum,
    };
    if setrlimit(Resource::As, updated).is_ok() {
        Ok(Some(new_soft))
    } else {
        Ok(None)
    }
}

#[cfg(not(target_os = "linux"))]
pub fn apply_process_memory_backstop(explicit_limit: Option<u64>) -> Result<Option<u64>, Error> {
    if let Some(bytes) = explicit_limit
        && bytes > 0
        && bytes < MIN_EXPLICIT_MEMORY_LIMIT
    {
        return Err(Error::UnsupportedCapability(
            "rgit.bombGuardMemoryLimit must be 0 or at least 16 MiB",
        ));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspection::encode_tree;
    use rgit_kernel::tree::TreeEntry;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn hash_tree(entries: &[TreeEntry<'_>]) -> Result<(ObjectId, Vec<u8>), Error> {
        let bytes = encode_tree(entries, HashKind::Sha1)?;
        let id = crate::write::hash_object(HashKind::Sha1, ObjectKind::Tree, &bytes)?;
        Ok((id, bytes))
    }

    fn synthetic_dag_bomb(
        fanout: usize,
        depth: usize,
    ) -> Result<(ObjectId, HashMap<ObjectId, Vec<u8>>), Error> {
        let mut store = HashMap::new();
        let blob_oid = Oid::Sha1([0xab; 20]);
        let names: Vec<Vec<u8>> = (0..fanout)
            .map(|i| format!("f{i:02}").into_bytes())
            .collect();

        let leaf_entries: Vec<TreeEntry<'_>> = names
            .iter()
            .map(|name| TreeEntry {
                mode: TreeMode::File,
                name: name.as_slice(),
                oid: blob_oid,
            })
            .collect();
        let (mut current_id, bytes) = hash_tree(&leaf_entries)?;
        store.insert(current_id, bytes);

        for _ in 0..depth {
            let entries: Vec<TreeEntry<'_>> = names
                .iter()
                .map(|name| TreeEntry {
                    mode: TreeMode::Tree,
                    name: name.as_slice(),
                    oid: current_id.oid(),
                })
                .collect();
            let (next_id, bytes) = hash_tree(&entries)?;
            store.insert(next_id, bytes);
            current_id = next_id;
        }
        Ok((current_id, store))
    }

    fn synthetic_diamond_dag(
        depth: usize,
    ) -> Result<(ObjectId, HashMap<ObjectId, Vec<u8>>), Error> {
        let mut store = HashMap::new();
        let blob_a = Oid::Sha1([0x11; 20]);
        let blob_b = Oid::Sha1([0x22; 20]);
        let (mut left_id, bytes_l) = hash_tree(&[TreeEntry {
            mode: TreeMode::File,
            name: b"a",
            oid: blob_a,
        }])?;
        let (mut right_id, bytes_r) = hash_tree(&[TreeEntry {
            mode: TreeMode::File,
            name: b"b",
            oid: blob_b,
        }])?;
        store.insert(left_id, bytes_l);
        store.insert(right_id, bytes_r);

        for level in 0..depth {
            let tag_l = format!("l{level}").into_bytes();
            let tag_r = format!("r{level}").into_bytes();
            let (next_l, bl) = hash_tree(&[
                TreeEntry {
                    mode: TreeMode::File,
                    name: tag_l.as_slice(),
                    oid: blob_a,
                },
                TreeEntry {
                    mode: TreeMode::Tree,
                    name: b"x",
                    oid: left_id.oid(),
                },
                TreeEntry {
                    mode: TreeMode::Tree,
                    name: b"y",
                    oid: right_id.oid(),
                },
            ])?;
            let (next_r, br) = hash_tree(&[
                TreeEntry {
                    mode: TreeMode::File,
                    name: tag_r.as_slice(),
                    oid: blob_b,
                },
                TreeEntry {
                    mode: TreeMode::Tree,
                    name: b"x",
                    oid: left_id.oid(),
                },
                TreeEntry {
                    mode: TreeMode::Tree,
                    name: b"y",
                    oid: right_id.oid(),
                },
            ])?;
            store.insert(next_l, bl);
            store.insert(next_r, br);
            left_id = next_l;
            right_id = next_r;
        }
        Ok((left_id, store))
    }

    #[test]
    fn dag_bomb_refused_in_o_unique_trees_with_typed_error() -> TestResult {
        let (root, store) = synthetic_dag_bomb(10, 9)?;
        assert_eq!(store.len(), 10);

        let mut tracker = DagTracker::new(BombGuardPolicy::default(), "ls-tree");
        let Err(err) =
            tracker.preflight_root(root, HashKind::Sha1, &mut |id| Ok(store[&id].clone()))
        else {
            return Err("10^10 DAG bomb must be refused".into());
        };

        assert!(
            tracker.dag_reads() <= store.len(),
            "expected <= {} reads, got {}",
            store.len(),
            tracker.dag_reads()
        );
        match err {
            Error::BombGuard(info) => {
                assert_eq!(info.limit_kind, BombGuardLimit::LogicalEntries);
                assert_eq!(info.limit, DEFAULT_MAX_LOGICAL_ENTRIES);
                assert!(info.observed > DEFAULT_MAX_LOGICAL_ENTRIES);
                let msg = info.to_string();
                assert!(msg.contains("--bomb-guard-max-entries"));
                assert!(msg.contains("rgit.bombGuardMaxEntries"));
                assert!(msg.contains("--unsafe-disable-bomb-guard"));
                assert!(msg.contains("rgit.bombGuard=false"));
            }
            other => return Err(format!("expected BombGuard error, got {other:?}").into()),
        }
        Ok(())
    }

    #[test]
    fn diamond_dag_without_sibling_dups_still_refused_in_o_unique_trees() -> TestResult {
        let (root, store) = synthetic_diamond_dag(30)?;
        assert_eq!(store.len(), 62);

        let mut tracker = DagTracker::new(BombGuardPolicy::default(), "checkout");
        let Err(err) =
            tracker.preflight_root(root, HashKind::Sha1, &mut |id| Ok(store[&id].clone()))
        else {
            return Err("diamond DAG bomb must be refused".into());
        };

        assert!(tracker.dag_reads() <= store.len());
        assert!(matches!(
            err,
            Error::BombGuard(ref e) if e.limit_kind == BombGuardLimit::LogicalEntries
        ));
        Ok(())
    }

    #[test]
    fn normal_tree_incurs_zero_dag_reads_in_on_tree_edge() -> TestResult {
        let mut tracker = DagTracker::new(BombGuardPolicy::default(), "ls-tree");
        let root = ObjectId::Sha1([0xff; 20]);
        for i in 0..200u16 {
            let mut raw = [0u8; 20];
            raw[..2].copy_from_slice(&i.to_be_bytes());
            let child = ObjectId::Sha1(raw);
            tracker.on_tree_edge(root, child, HashKind::Sha1, true, &mut |_| {
                Err(Error::Other(
                    "normal unique trees must never trigger DAG reads".into(),
                ))
            })?;
        }
        assert_eq!(tracker.dag_reads(), 0);
        Ok(())
    }

    #[test]
    fn scaling_dag_preflight_is_linear_in_unique_trees_n_2n_4n() -> TestResult {
        let mut reads = Vec::new();
        for depth in [10usize, 20, 40] {
            let (root, store) = synthetic_dag_bomb(10, depth)?;
            let mut tracker = DagTracker::new(BombGuardPolicy::default(), "ls-tree");
            let Err(err) =
                tracker.preflight_root(root, HashKind::Sha1, &mut |id| Ok(store[&id].clone()))
            else {
                return Err("bomb must refuse".into());
            };
            assert!(matches!(err, Error::BombGuard(_)));
            reads.push(tracker.dag_reads());
        }
        assert!(reads[0] <= 11);
        assert!(reads[1] <= 21);
        assert!(reads[2] <= 41);
        Ok(())
    }

    #[test]
    fn multi_root_memo_reuse_avoids_rereading_and_scales_linearly() -> TestResult {
        // Build N distinct leaf trees across two roots, each leaf duplicated twice
        // inside root 2; verifying total DAG reads is strictly N (never O(N^2)).
        let mut store = HashMap::new();
        let mut sub_ids = Vec::new();
        for i in 0..64u16 {
            let mut raw = [0u8; 20];
            raw[..2].copy_from_slice(&i.to_be_bytes());
            let name = format!("f{i}").into_bytes();
            let (id, bytes) = hash_tree(&[TreeEntry {
                mode: TreeMode::File,
                name: name.as_slice(),
                oid: Oid::Sha1(raw),
            }])?;
            store.insert(id, bytes);
            sub_ids.push(id);
        }
        let mut tracker = DagTracker::new(BombGuardPolicy::default(), "diff-tree");
        let root_a = ObjectId::Sha1([0xee; 20]);
        for &sub in &sub_ids {
            // First sight: zero reads.
            tracker.on_tree_edge(root_a, sub, HashKind::Sha1, false, &mut |id| {
                Ok(store[&id].clone())
            })?;
            // Second sight: reads `sub` once and caches in `self.memo`.
            tracker.on_tree_edge(root_a, sub, HashKind::Sha1, false, &mut |id| {
                Ok(store[&id].clone())
            })?;
            // Third sight: hits `self.memo` with zero extra reads!
            tracker.on_tree_edge(root_a, sub, HashKind::Sha1, false, &mut |id| {
                Ok(store[&id].clone())
            })?;
        }
        assert_eq!(tracker.dag_reads(), sub_ids.len());
        Ok(())
    }

    #[test]
    fn write_budget_checks_usable_free_space_and_write_cap() -> TestResult {
        let policy = BombGuardPolicy::default();

        // 97 MiB projected on 100 MiB available -> usable is 93.75 MiB -> FreeSpace refusal
        // reporting the actual usable limit (93.75 MiB < 97 MiB), never claiming 97 > 100!
        let avail_100m = 100 * 1024 * 1024;
        let usable_100m = BombGuardPolicy::usable_free_space(avail_100m);
        let Err(err) =
            policy.check_write_budget("clone", 97 * 1024 * 1024, false, Some(avail_100m))
        else {
            return Err("must refuse above usable free space".into());
        };
        match err {
            Error::BombGuard(info) => {
                assert_eq!(info.limit_kind, BombGuardLimit::FreeSpace);
                assert_eq!(info.limit, usable_100m);
                assert!(info.observed > info.limit);
                assert!(info.to_string().contains("usable after headroom reserve"));
            }
            other => return Err(format!("expected FreeSpace, got {other:?}").into()),
        }

        // 101 GiB projected on 500 GiB free disk -> WriteBytes refusal (32 GiB cap).
        let Err(err) = policy.check_write_budget(
            "clone",
            101 * 1024 * 1024 * 1024,
            false,
            Some(500 * 1024 * 1024 * 1024),
        ) else {
            return Err("must refuse above write-byte cap".into());
        };
        assert!(matches!(
            err,
            Error::BombGuard(ref e) if e.limit_kind == BombGuardLimit::WriteBytes
        ));

        // 2 GiB projected on 70 GiB free disk -> allowed.
        policy.check_write_budget(
            "clone",
            2 * 1024 * 1024 * 1024,
            false,
            Some(70 * 1024 * 1024 * 1024),
        )?;

        // Disabled policy bypasses Layer 2.
        let disabled = BombGuardPolicy {
            enabled: false,
            ..BombGuardPolicy::default()
        };
        disabled.check_write_budget(
            "clone",
            101 * 1024 * 1024 * 1024,
            false,
            Some(70 * 1024 * 1024 * 1024),
        )?;
        Ok(())
    }

    #[test]
    fn small_nonzero_memory_limit_is_rejected_and_16m_plus_accepted() -> TestResult {
        let too_small = crate::store::config_stack::pair(b"rgit.bombGuardMemoryLimit=1M")?;
        let mut policy = BombGuardPolicy::default();
        assert!(policy.apply_entries(std::iter::once(&too_small)).is_err());

        let valid_32m = crate::store::config_stack::pair(b"rgit.bombGuardMemoryLimit=32M")?;
        policy.apply_entries(std::iter::once(&valid_32m))?;
        assert_eq!(policy.memory_limit, Some(32 * 1024 * 1024));

        let disable_zero = crate::store::config_stack::pair(b"rgit.bombGuardMemoryLimit=0")?;
        policy.apply_entries(std::iter::once(&disable_zero))?;
        assert_eq!(policy.memory_limit, Some(0));
        Ok(())
    }

    #[test]
    fn live_write_budget_enforces_streaming_cap_and_refunds_short_writes() -> TestResult {
        let policy = BombGuardPolicy {
            max_write_bytes: 1024,
            check_free_space: false,
            ..BombGuardPolicy::default()
        };
        let live = LiveWriteBudget::new(policy, "checkout", None);
        live.charge(512)?;
        // Simulate a short write of only 256 bytes out of 512 reserved: refund 256.
        live.refund(256);
        live.charge(768)?; // 256 + 768 == 1024 exact cap -> allowed!
        let Err(err) = live.charge(1) else {
            return Err("above cap must fail".into());
        };
        assert!(matches!(
            err,
            Error::BombGuard(ref e) if e.limit_kind == BombGuardLimit::WriteBytes
        ));
        Ok(())
    }
}
