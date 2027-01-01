use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufWriter, Read, Seek, SeekFrom, Write},
};

use rgit_kernel::oid::Oid;

use crate::{
    Error, ObjectId, Repository,
    fsx::{Anchor, Kind, Meta},
    inspection::store_corrupt,
    store::{
        bitmap, loose, midx,
        odb::{Object, ObjectDatabase, PACK_INDEX_LIMIT, PackInventory, ReadSession},
        pack::{
            PackStream,
            repack_plan::{
                DEFAULT_PLANNER_MEMORY_LIMIT, PLAN_SPILL_FILE, PlannedPack, PlannerConfig,
                write_planned_pack,
            },
            transfer::encode_index,
            write::{HEADER, PackWriter},
        },
    },
    write::{LockFile, failpoint, object::unique_suffix},
};

use super::{
    MAX_OBJECTS, Storage, changed, check_file,
    pack_plumbing::{
        filter_cruft_by_expiration, mtime_u32, parse_cruft_expiration, publish_sidecar_at,
        write_rev_index_configured,
    },
    prune::{sync_dir, unlink_in},
};

mod recovery;

const MIDX: &[u8] = b"multi-pack-index";
const MAX_PACKS: usize = crate::store::odb::PACK_LIMIT;
const MIN_PACK_SIZE: u64 = 1024 * 1024;
/// Default minimum eligible pack bytes (`16 MiB`) for `rgit.repackPlanner=auto`
/// ratio-based bloat promotion (absolute threshold is `4×` = `64 MiB`).
const DEFAULT_AUTO_BLOAT_MIN_BYTES: u64 = 16 * 1024 * 1024;
/// Private, non-authoritative anchored file under `objects/info/` recording the
/// sorted checksums of packs already produced by `rgit`'s hierarchical planner so
/// repeated `gc --no-detach` / `repack -a -d` runs stay strictly idempotent.
const PLANNED_PACKS_FILE: &[u8] = b"rgit-repack-planned";
const PLANNED_PACKS_MAGIC: &[u8; 4] = b"RGP1";

/// Policy for selecting the hierarchical delta planner on full repacks (`rgit.repackPlanner`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum RepackPlannerMode {
    /// Fast `O(packs)` header-only bloat pre-check decides whether an ordinary full
    /// repack stays on fast verified reuse or auto-promotes to deterministic
    /// hierarchical delta recomputation.
    #[default]
    Auto,
    /// Always run deterministic hierarchical delta planning on full repacks (`-a` / `gc`)
    /// without requiring `-f` / `--aggressive`.
    Hierarchical,
    /// Never auto-promote during ordinary reuse repacks (`-f` / `--no-reuse-delta` /
    /// `--aggressive` still use the hierarchical planner).
    Legacy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct RepackPlannerPolicy {
    pub mode: RepackPlannerMode,
    pub auto_bloat_min_bytes: u64,
}

impl Default for RepackPlannerPolicy {
    fn default() -> Self {
        Self {
            mode: RepackPlannerMode::Auto,
            auto_bloat_min_bytes: DEFAULT_AUTO_BLOAT_MIN_BYTES,
        }
    }
}

/// Deterministic telemetry from the most recent repack bloat pre-check on this thread.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RepackBloatTelemetry {
    pub scanned_packs: usize,
    pub skipped_planned_packs: usize,
    pub eligible_pack_bytes: u64,
    pub scanned_objects: u64,
    pub commit_count: u64,
    pub bloated_delta_bytes: u64,
    pub bloated_full_blob_bytes: u64,
    pub compressible_full_blob_bytes: u64,
    pub promoted: bool,
}

std::thread_local! {
    static LAST_REPACK_BLOAT: std::cell::Cell<RepackBloatTelemetry> =
        const { std::cell::Cell::new(RepackBloatTelemetry {
            scanned_packs: 0,
            skipped_planned_packs: 0,
            eligible_pack_bytes: 0,
            scanned_objects: 0,
            commit_count: 0,
            bloated_delta_bytes: 0,
            bloated_full_blob_bytes: 0,
            compressible_full_blob_bytes: 0,
            promoted: false,
        }) };
}

#[doc(hidden)]
pub fn reset_repack_bloat_telemetry() {
    LAST_REPACK_BLOAT.set(RepackBloatTelemetry::default());
}

#[doc(hidden)]
pub fn last_repack_bloat_telemetry() -> RepackBloatTelemetry {
    LAST_REPACK_BLOAT.get()
}

fn record_bloat_telemetry(report: crate::store::pack::PackBloatReport, promoted: bool) {
    LAST_REPACK_BLOAT.set(RepackBloatTelemetry {
        scanned_packs: report.scanned_packs,
        skipped_planned_packs: report.skipped_planned_packs,
        eligible_pack_bytes: report.eligible_pack_bytes,
        scanned_objects: report.scanned_objects,
        commit_count: report.commit_count,
        bloated_delta_bytes: report.bloated_delta_bytes,
        bloated_full_blob_bytes: report.bloated_full_blob_bytes,
        compressible_full_blob_bytes: report.compressible_full_blob_bytes,
        promoted,
    });
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RepackOptions {
    pub all: bool,
    pub delete: bool,
    pub write_midx: bool,
    pub write_bitmap: bool,
    /// Leave objects borrowed from alternate object directories outside the
    /// new pack (`-l`). Without it, `-a` copies every reachable object that
    /// only an alternate holds, so the repository no longer depends on it.
    pub local: bool,
    /// Override `pack.writeReverseIndex` (defaults to repository config, else `true`).
    pub write_rev_index: Option<bool>,
    /// Split output packs at this byte size (`--max-pack-size` / `pack.packSizeLimit`).
    /// `Some(0)` disables any configured limit; positive values below 1 MiB clamp to 1 MiB.
    pub max_pack_size: Option<u64>,
    /// Override whether `.keep` pack objects are packed into the new pack
    /// (`Some(true)` for `--pack-kept-objects`, `Some(false)` for `--no-pack-kept-objects`).
    pub pack_kept_objects: Option<bool>,
    /// Recompute all deltas from scratch without reusing existing packed delta
    /// records (`-f` / `--no-reuse-delta`).
    pub no_reuse_delta: bool,
}

impl Repository {
    /// Enumerate promisor blobs without a fetch or any mutation. Check the
    /// whole selection against the current index before reporting any IDs.
    pub fn preview_filtered_blobs(&self, limit: u64) -> Result<Vec<ObjectId>, Error> {
        if !crate::transport::promisor::configured(&self.inner) {
            return Err(Error::UnsupportedCapability(
                "--drop-filtered requires a promisor remote",
            ));
        }
        let storage = Storage::open(self)?;
        storage.pack_policy(true)?;
        let mut reader = ReadSession::new(&storage.db);
        let mut candidates = BTreeSet::new();
        for (name, rows) in reader.physical_pack_inventory(false)? {
            let marker = [b"pack/".as_slice(), &sibling(&name, b".promisor")].concat();
            if storage.objects.lstat(&marker)?.is_some() {
                candidates.extend(rows.into_keys());
            }
        }
        let mut roots = Vec::new();
        storage.index_roots(&storage.git, &mut roots)?;
        let indexed: BTreeSet<_> = roots.into_iter().map(|(id, _)| id).collect();
        let mut result = Vec::new();
        for id in candidates {
            let object = reader.read_packed_local(id)?;
            if object.kind == rgit_kernel::oid::ObjectKind::Blob
                && object.data.len() as u64 >= limit
            {
                if indexed.contains(&id) {
                    return Err(Error::UnsupportedCapability(
                        "cannot drop a blob referenced by the current index",
                    ));
                }
                result.push(id.into());
            }
        }
        Ok(result)
    }

    pub fn repack_geometric(&self, options: RepackOptions, factor: u64) -> Result<(), Error> {
        self.repack_geometric_with_kept(options, factor, &[])
    }

    pub fn repack_geometric_with_kept(
        &self,
        mut options: RepackOptions,
        factor: u64,
        keep_packs: &[Vec<u8>],
    ) -> Result<(), Error> {
        if factor < 2 || options.all {
            return Err(Error::UnsupportedCapability(
                "geometric repack requires a factor of at least 2 and excludes -a/-A",
            ));
        }
        let kept_cli = normalize_keep_packs(keep_packs)?;
        let max_pack_size = resolve_max_pack_size(self, options.max_pack_size)?;
        options.max_pack_size = max_pack_size;
        options.write_bitmap |= self.config_bool("repack.writebitmaps")? == Some(true);
        if options.write_bitmap && !options.write_midx {
            return Err(Error::UnsupportedCapability(
                "geometric bitmaps require --write-midx",
            ));
        }
        let storage = Storage::open(self)?;
        storage.pack_policy(true)?;
        storage.deletion_policy(options.delete)?;
        let _ = resolve_repack_planner_policy(self)?;
        let _ = resolve_planner_config(self)?;
        let mut input = if options.no_reuse_delta && !options.write_bitmap {
            Inputs::read_checked_trailers(&storage)?
        } else {
            Inputs::read(&storage)?
        };
        input.scan_keeps(&storage, options, |name| kept_cli.contains(name))?;
        let (retire, mut selected) = input.geometric_batch_excluding(factor, &kept_cli);
        input.stale.retain(|name, _| retire.contains(name));
        selected.extend(input.loose.keys().filter(|id| !input.is_packed(id)));
        if selected.is_empty() && !(options.write_midx || options.delete && !input.loose.is_empty())
        {
            return Ok(());
        }
        if storage.db.alternate_count() > 0 {
            options.write_bitmap = false;
        }
        input.run(
            &storage,
            options,
            &selected,
            PackStrategy {
                retire_only: Some(&retire),
                prefer_largest: true,
                keep_packs: &kept_cli,
                ..Default::default()
            },
            |_| options.delete,
        )
    }

    pub fn repack(&self, options: RepackOptions) -> Result<(), Error> {
        self.repack_with_kept(options, &[])
    }

    pub fn repack_with_kept(
        &self,
        mut options: RepackOptions,
        keep_packs: &[Vec<u8>],
    ) -> Result<(), Error> {
        let kept_cli = normalize_keep_packs(keep_packs)?;
        let max_pack_size = resolve_max_pack_size(self, options.max_pack_size)?;
        options.max_pack_size = max_pack_size;
        let storage = Storage::open(self)?;
        options.write_bitmap |= self.config_bool("repack.writebitmaps")? == Some(true);
        if options.write_bitmap {
            options.all = true;
        }
        repack_policy(&storage, !options.all && !options.write_midx)?;
        storage.deletion_policy(options.delete)?;
        let planner_policy = resolve_repack_planner_policy(self)?;
        let _ = resolve_planner_config(self)?;
        // A missing or unparseable cache entry takes the ordinary checked read path.
        let mut known = bitmap::Inventory::default();
        let defer_verify_for_planner = !options.write_bitmap
            && (options.no_reuse_delta
                || (options.all && planner_policy.mode != RepackPlannerMode::Legacy));
        let mut input = if options.write_bitmap {
            Inputs::read_with(&storage, |reader| {
                reader.pack_inventory_for_bitmap(&mut known)
            })?
        } else if defer_verify_for_planner {
            Inputs::read_checked_trailers(&storage)?
        } else {
            Inputs::read(&storage)?
        };
        if options.all {
            input.scan_keeps(&storage, options, |name| kept_cli.contains(name))?;
        }
        // Match Git's kept-pack rules:
        // - Disable single-pack bitmaps first for unconditional disqualifiers
        //   (split packs, `--keep-pack`, or local-only alternates) so implicit
        //   `pack_dot_keep` is only enabled when a single-pack bitmap will
        //   actually be written.
        // - `.keep` packs are excluded unless `--pack-kept-objects` is enabled
        //   (or implicitly when writing a single-pack bitmap without MIDX and
        //   `--no-pack-kept-objects` was not passed).
        // - `--keep-pack=<name>` packs are excluded from repacking and preserved
        //   intact.
        let has_excluded_cli_keep = input.packs.keys().any(|name| kept_cli.contains(name));
        if storage.db.alternate_count() > 0 && (!options.all || options.local) {
            options.write_bitmap = false;
        }
        if options.write_bitmap
            && !options.write_midx
            && (max_pack_size.is_some() || has_excluded_cli_keep)
        {
            options.write_bitmap = false;
        }
        let pack_dot_keep = options
            .pack_kept_objects
            .unwrap_or(options.write_bitmap && !options.write_midx);
        let has_excluded_dot_keep =
            !pack_dot_keep && input.packs.keys().any(|name| input.pinned(name));
        if options.write_bitmap && !options.write_midx && has_excluded_dot_keep {
            options.write_bitmap = false;
        }
        let mut kept_excluded_ids = BTreeSet::new();
        for (name, rows) in &input.packs {
            let dot_keep = input.pinned(name);
            let cli_keep = kept_cli.contains(name);
            if cli_keep || (dot_keep && !pack_dot_keep) {
                kept_excluded_ids.extend(rows.keys().copied());
            }
        }
        let mut selected: BTreeSet<_> = input
            .loose
            .keys()
            .filter(|oid| {
                (options.all || !input.is_packed(oid)) && !kept_excluded_ids.contains(oid)
            })
            .copied()
            .collect();
        if options.all {
            for (name, rows) in &input.packs {
                if input.pack_files.contains_key(&sibling(name, b".mtimes")) {
                    continue;
                }
                let dot_keep = input.pinned(name);
                let cli_keep = kept_cli.contains(name);
                if cli_keep || (dot_keep && !pack_dot_keep) {
                    continue;
                }
                for &oid in rows.keys() {
                    if !kept_excluded_ids.contains(&oid) {
                        selected.insert(oid);
                    }
                }
            }
        }
        if storage.db.alternate_count() > 0 {
            if options.all && !options.local {
                let roots = storage.roots()?;
                let shallow = storage.graph_policy()?;
                let covered =
                    if shallow.is_empty() && self.config_bool("pack.usebitmaps")? != Some(false) {
                        let ids = roots.iter().map(|&(id, _)| id).collect::<Vec<_>>();
                        bitmap::objects(
                            &storage.objects,
                            &storage.db,
                            storage.hash,
                            &ids,
                            &[],
                            bitmap::Query::Transfer,
                        )?
                    } else {
                        None
                    };
                if let Some(covered) = covered {
                    let types = covered
                        .iter()
                        .map(|&(kind, id)| (id, kind))
                        .collect::<BTreeMap<_, _>>();
                    for (id, expected) in roots {
                        let actual = types
                            .get(&id)
                            .ok_or(crate::store::Error::MissingObject(id))?;
                        super::expect_kind(expected, *actual)?;
                    }
                    selected.extend(
                        types
                            .into_keys()
                            .filter(|id| !kept_excluded_ids.contains(id)),
                    );
                } else {
                    let mut known_closure = super::Reachable::default();
                    let mut absent = BTreeSet::new();
                    if input.has_promisor_packs() {
                        let closure = input.promisor_closure(&storage, &shallow)?;
                        for (oid, kind) in closure.absent {
                            absent.insert(oid);
                            known_closure
                                .links
                                .entry(oid)
                                .or_insert((kind, Some(Vec::new())));
                        }
                    }
                    let reachable = storage.closure(roots, &shallow, false, known_closure)?;
                    selected.extend(
                        reachable
                            .links
                            .keys()
                            .copied()
                            .filter(|id| !absent.contains(id) && !kept_excluded_ids.contains(id)),
                    );
                }
            } else {
                // A bitmap needs a closed object set, which a pack that
                // borrows from alternates cannot provide.
                options.write_bitmap = false;
            }
        }
        input.run(
            &storage,
            options,
            &selected,
            PackStrategy {
                known_links: Some(bitmap::Known::Packed(known)),
                keep_packs: &kept_cli,
                ..Default::default()
            },
            |_| options.delete,
        )
    }

    /// Repack reachable objects into a normal pack and unreachable objects into
    /// a separate cruft pack with a `.mtimes` v1 sidecar. When `expiration` is
    /// given, unreachable objects whose mtime is `<= cutoff` (and not reachable
    /// from a newer kept cruft object) are expired.
    pub fn repack_cruft(
        &self,
        options: RepackOptions,
        expiration: Option<&str>,
    ) -> Result<(), Error> {
        self.repack_cruft_with_kept(options, expiration, &[])
    }

    pub fn repack_cruft_with_kept(
        &self,
        mut options: RepackOptions,
        expiration: Option<&str>,
        keep_packs: &[Vec<u8>],
    ) -> Result<(), Error> {
        let kept_cli = normalize_keep_packs(keep_packs)?;
        let max_pack_size = resolve_max_pack_size(self, options.max_pack_size)?;
        options.max_pack_size = max_pack_size;
        let cutoff = expiration
            .map(parse_cruft_expiration)
            .transpose()?
            .flatten();
        let storage = Storage::open(self)?;
        storage.pack_policy(true)?;
        storage.deletion_policy(options.delete)?;
        options.all = true;
        options.write_bitmap |= self.config_bool("repack.writebitmaps")? == Some(true);
        let shallow = storage.graph_policy()?;
        let planner_policy = resolve_repack_planner_policy(self)?;
        let _ = resolve_planner_config(self)?;
        let defer_verify_for_planner = !options.write_bitmap
            && (options.no_reuse_delta || planner_policy.mode != RepackPlannerMode::Legacy);
        let mut input = if defer_verify_for_planner {
            Inputs::read_checked_trailers(&storage)?
        } else {
            Inputs::read(&storage)?
        };
        input.scan_keeps(&storage, options, |name| kept_cli.contains(name))?;
        let mut known_closure = super::Reachable::default();
        let mut absent = BTreeSet::new();
        let promisor_present = if input.has_promisor_packs() {
            let closure = input.promisor_closure(&storage, &shallow)?;
            for (oid, kind) in closure.absent {
                absent.insert(oid);
                known_closure
                    .links
                    .entry(oid)
                    .or_insert((kind, Some(Vec::new())));
            }
            Some(closure.present)
        } else {
            None
        };
        let reachable = storage.closure(storage.roots()?, &shallow, false, known_closure)?;
        let mut reachable_ids: BTreeSet<Oid> = reachable
            .links
            .keys()
            .filter(|id| !absent.contains(id))
            .filter(|id| !options.local || input.is_packed(id) || input.loose.contains_key(id))
            .copied()
            .collect();
        if storage.db.alternate_count() > 0 && options.local {
            options.write_bitmap = false;
        }
        let has_excluded_cli_keep = input.packs.keys().any(|name| kept_cli.contains(name));
        if options.write_bitmap
            && !options.write_midx
            && (max_pack_size.is_some() || has_excluded_cli_keep)
        {
            options.write_bitmap = false;
        }
        let pack_dot_keep = options
            .pack_kept_objects
            .unwrap_or(options.write_bitmap && !options.write_midx);
        let has_excluded_dot_keep =
            !pack_dot_keep && input.packs.keys().any(|name| input.pinned(name));
        if options.write_bitmap && !options.write_midx && has_excluded_dot_keep {
            options.write_bitmap = false;
        }
        // Keep objects already covered by excluded `.keep` or `--keep-pack` packs out of the new main pack.
        for (name, rows) in &input.packs {
            let dot_keep = input.pinned(name);
            let cli_keep = kept_cli.contains(name);
            if cli_keep || (dot_keep && !pack_dot_keep) {
                for id in rows.keys() {
                    reachable_ids.remove(id);
                }
            }
        }
        input.run_cruft(
            &storage,
            options,
            &reachable_ids,
            cutoff,
            PackStrategy {
                known_links: Some(crate::store::bitmap::Known::Reachable(&reachable.links)),
                keep_packs: &kept_cli,
                promisor_present: promisor_present.as_ref(),
                ..Default::default()
            },
            false,
        )
    }
}

static EMPTY_KEEP_PACKS: BTreeSet<Vec<u8>> = BTreeSet::new();

pub(super) struct PackStrategy<'a> {
    pub gc: Option<super::gc::GcGuards<'a>>,
    pub aggressive: bool,
    pub keep: Option<&'a [u8]>,
    pub keep_packs: &'a BTreeSet<Vec<u8>>,
    pub retire_only: Option<&'a BTreeSet<Vec<u8>>>,
    pub prefer_largest: bool,
    pub known_links: Option<bitmap::Known<'a>>,
    pub promisor_present: Option<&'a BTreeSet<Oid>>,
}

impl Default for PackStrategy<'_> {
    fn default() -> Self {
        Self {
            gc: None,
            aggressive: false,
            keep: None,
            keep_packs: &EMPTY_KEEP_PACKS,
            retire_only: None,
            prefer_largest: false,
            known_links: None,
            promisor_present: None,
        }
    }
}

#[derive(Default)]
pub(super) struct PromisorClosure {
    pub(super) present: BTreeSet<Oid>,
    pub(super) absent: BTreeMap<Oid, rgit_kernel::oid::ObjectKind>,
}

pub(super) struct Inputs<'a> {
    pub(super) loose: BTreeMap<Oid, Meta>,
    packs: PackInventory,
    pack_files: BTreeMap<Vec<u8>, Meta>,
    /// Original notes by index name. Metadata stays in pack_files for CAS.
    stale: BTreeMap<Vec<u8>, Vec<u8>>,
    midx: Option<Vec<u8>>,
    reader: ReadSession<&'a ObjectDatabase>,
}

impl<'a> Inputs<'a> {
    pub(super) fn is_packed(&self, id: &Oid) -> bool {
        self.packs.values().any(|rows| rows.contains_key(id))
    }

    pub(super) fn is_promisor(&self, index: &[u8]) -> bool {
        self.pack_files.contains_key(&sibling(index, b".promisor"))
    }

    pub(super) fn has_promisor_packs(&self) -> bool {
        self.packs.keys().any(|name| self.is_promisor(name))
    }

    /// Compute the local objects transitively reachable from `.promisor` packs
    /// (preserving promisor provenance across lazily-fetched loose trees/blobs)
    /// and the absent objects they validly promise, without ever triggering a
    /// lazy network fetch.
    pub(super) fn promisor_closure(
        &mut self,
        storage: &Storage<'_>,
        shallow: &BTreeSet<Oid>,
    ) -> Result<PromisorClosure, Error> {
        let mut closure = PromisorClosure::default();
        if !self.has_promisor_packs() {
            return Ok(closure);
        }
        let mut queue = Vec::new();
        for (name, rows) in &self.packs {
            if !self.is_promisor(name) {
                continue;
            }
            for &id in rows.keys() {
                if closure.present.insert(id) {
                    queue.push(id);
                }
            }
        }
        let mut edges = 0usize;
        while let Some(id) = queue.pop() {
            let (kind, _) = self.reader.read_header(id)?;
            if kind == rgit_kernel::oid::ObjectKind::Blob {
                continue;
            }
            let object = self.reader.read(id)?;
            for (target, target_kind) in
                crate::transport::object_links(storage.hash, &object).map_err(super::boxed)?
            {
                if object.kind == rgit_kernel::oid::ObjectKind::Commit
                    && target_kind == rgit_kernel::oid::ObjectKind::Commit
                    && shallow.contains(&id)
                {
                    continue;
                }
                edges += 1;
                if edges > super::MAX_WALK_EDGES {
                    return Err(crate::store::Error::Limit("promisor links").into());
                }
                if self.is_packed(&target)
                    || self.loose.contains_key(&target)
                    || self.reader.contains_local(target)?
                {
                    if closure.present.insert(target) {
                        if closure.present.len() + closure.absent.len() > MAX_OBJECTS {
                            return Err(crate::store::Error::Limit("promisor objects").into());
                        }
                        queue.push(target);
                    }
                } else {
                    if !closure.absent.contains_key(&target)
                        && closure.present.len() + closure.absent.len() >= MAX_OBJECTS
                    {
                        return Err(crate::store::Error::Limit("promisor objects").into());
                    }
                    closure.absent.entry(target).or_insert(target_kind);
                }
            }
        }
        Ok(closure)
    }

    pub(super) fn read(storage: &'a Storage<'_>) -> Result<Self, Error> {
        Self::read_visiting(storage, |_, _| {})
    }

    pub(super) fn read_checked_trailers(storage: &'a Storage<'_>) -> Result<Self, Error> {
        Self::read_with(storage, |reader| reader.pack_inventory_checked_trailers())
    }

    pub(super) fn read_visiting(
        storage: &'a Storage<'_>,
        mut visit: impl FnMut(Oid, &Object) + Send,
    ) -> Result<Self, Error> {
        Self::read_with(storage, |reader| {
            reader.pack_inventory_visiting(true, &mut visit)
        })
    }

    fn read_with(
        storage: &'a Storage<'_>,
        mut scan: impl FnMut(
            &mut ReadSession<&'a ObjectDatabase>,
        ) -> Result<PackInventory, crate::store::Error>,
    ) -> Result<Self, Error> {
        let first = Self::inventory(storage, &mut scan)?;
        if first.validate_loose(storage)? {
            return Ok(first);
        }
        // A cooperating Git process can repack between the snapshot and the
        // first open of a loose file. Restart from the packs it published.
        let latest = Self::inventory(storage, &mut scan)?;
        if !latest.validate_loose(storage)?
            || first
                .loose
                .keys()
                .any(|id| !latest.loose.contains_key(id) && !latest.is_packed(id))
        {
            return Err(changed("loose object inventory"));
        }
        Ok(latest)
    }

    fn validate_loose(&self, storage: &Storage<'_>) -> Result<bool, Error> {
        failpoint("maintenance.before-loose-validation")?;
        for &id in self.loose.keys() {
            if loose::read(&storage.objects, id)?.is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn inventory(
        storage: &'a Storage<'_>,
        scan: impl FnOnce(
            &mut ReadSession<&'a ObjectDatabase>,
        ) -> Result<PackInventory, crate::store::Error>,
    ) -> Result<Self, Error> {
        let mut reader = ReadSession::new(&storage.db);
        let packs = scan(&mut reader)?;
        let loose = storage.loose()?;
        let mut pack_files = BTreeMap::new();
        let mut midx = None;
        if storage.objects.lstat(b"pack")?.is_some() {
            let pack = storage.objects.sub(b"pack")?;
            midx = midx::read(&pack, MIDX, storage.hash, PACK_INDEX_LIMIT)?;
            let rebuilt: BTreeSet<_> = reader.rebuilt_indexes().collect();
            for index in packs.keys() {
                for ext in [
                    b".idx".as_slice(),
                    b".pack",
                    b".keep",
                    b".rev",
                    b".bitmap",
                    b".mtimes",
                    b".promisor",
                ] {
                    let name = sibling(index, ext);
                    if let Some(meta) = pack.lstat(&name)? {
                        if !matches!(meta.kind, Kind::File { .. }) {
                            return Err(store_corrupt("non-regular pack or pack sidecar"));
                        }
                        pack_files.insert(name, meta);
                    } else if ext == b".pack"
                        || (ext == b".idx" && !rebuilt.contains(index.as_slice()))
                    {
                        return Err(changed("pack inventory"));
                    }
                }
            }
        }
        Ok(Self {
            loose,
            packs,
            pack_files,
            stale: BTreeMap::new(),
            midx,
            reader,
        })
    }

    pub(super) fn run(
        mut self,
        storage: &Storage<'_>,
        options: RepackOptions,
        selected: &BTreeSet<Oid>,
        strategy: PackStrategy<'_>,
        prune: impl Fn(Oid) -> bool,
    ) -> Result<(), Error> {
        if selected.len() > MAX_OBJECTS {
            return Err(crate::store::Error::Limit("repack object count").into());
        }
        let planner_policy = resolve_repack_planner_policy(storage.repo)?;
        let planner_config = resolve_planner_config(storage.repo)?;
        if selected.is_empty() && self.packs.is_empty() {
            return Ok(());
        }
        let full_repack = options.all && strategy.retire_only.is_none();
        let eligible_packs: BTreeSet<Vec<u8>> = self
            .packs
            .keys()
            .filter(|name| {
                Some(name.as_slice()) != strategy.keep
                    && !strategy.keep_packs.contains(*name)
                    && !self.pinned(name)
                    && !self.pack_files.contains_key(&sibling(name, b".mtimes"))
            })
            .cloned()
            .collect();
        let planned_packs = load_planned_packs(&storage.objects, storage.hash);
        let planned_ids: BTreeSet<Oid> = planned_packs.keys().copied().collect();
        let explicit_recompute = strategy.aggressive || options.no_reuse_delta;
        let auto_promote = if explicit_recompute || !full_repack || selected.is_empty() {
            record_bloat_telemetry(crate::store::pack::PackBloatReport::default(), false);
            false
        } else {
            match planner_policy.mode {
                RepackPlannerMode::Legacy => {
                    record_bloat_telemetry(crate::store::pack::PackBloatReport::default(), false);
                    false
                }
                RepackPlannerMode::Hierarchical => {
                    record_bloat_telemetry(crate::store::pack::PackBloatReport::default(), true);
                    true
                }
                RepackPlannerMode::Auto => {
                    let report = self
                        .reader
                        .inspect_pack_bloat(&eligible_packs, &planned_ids)?;
                    let promote = report.should_promote(planner_policy.auto_bloat_min_bytes);
                    record_bloat_telemetry(report, promote);
                    promote
                }
            }
        };
        let force_recompute = explicit_recompute || auto_promote;
        // When upfront verification was deferred for `auto` mode and bloat did not
        // promote, verify the opened catalog before retention or record reuse.
        if !force_recompute && options.max_pack_size.is_none() {
            self.reader.ensure_inventory_verified()?;
        }
        let shallow = storage.graph_policy()?;
        let computed_promisor = if self.has_promisor_packs() && strategy.promisor_present.is_none()
        {
            Some(self.promisor_closure(storage, &shallow)?.present)
        } else {
            None
        };
        let promisor_present = strategy.promisor_present.or(computed_promisor.as_ref());
        let (mut promisor_selected, local_selected): (BTreeSet<Oid>, BTreeSet<Oid>) =
            if let Some(promisor_present) = promisor_present {
                selected
                    .iter()
                    .copied()
                    .partition(|id| promisor_present.contains(id))
            } else {
                (BTreeSet::new(), selected.clone())
            };
        // An ordinary kept duplicate cannot carry a promise when a marked
        // input retires. Preserve all roots from eligible marked packs.
        if full_repack && options.delete {
            for name in &eligible_packs {
                if self.is_promisor(name) {
                    promisor_selected.extend(self.packs[name].keys().copied());
                }
            }
            if promisor_selected.len() + local_selected.len() > MAX_OBJECTS {
                return Err(crate::store::Error::Limit("repack object count").into());
            }
        }
        let roots = if options.write_bitmap && shallow.is_empty() {
            storage
                .refs()?
                .into_iter()
                .map(|(oid, _)| oid)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let transaction = crate::write::Advisory::acquire(&storage.objects, b"rgit-maintenance")?;
        repack_policy(
            storage,
            !options.all && !options.write_midx && strategy.retire_only.is_none(),
        )?;
        let created_pack_dir = storage.objects.mkdir(b"pack")?;
        if created_pack_dir {
            storage
                .objects
                .sync_component(crate::fsx::FsyncComponent::Pack)?;
        }
        let pack = storage.objects.sub(b"pack")?;
        self.confirm_packs(&pack)?;

        let find_retained =
            |subset: &BTreeSet<Oid>, want_promisor: bool| -> Option<(Vec<u8>, Oid)> {
                if force_recompute
                    || strategy.keep.is_some()
                    || !strategy.keep_packs.is_empty()
                    || options.max_pack_size.is_some()
                    || subset.is_empty()
                    || !self.loose.is_empty()
                {
                    return None;
                }
                self.packs.iter().find_map(|(name, rows)| {
                    if self.is_promisor(name) != want_promisor
                        || self.pack_files.contains_key(&sibling(name, b".keep"))
                        || self.pack_files.contains_key(&sibling(name, b".mtimes"))
                    {
                        return None;
                    }
                    let (hash, _) = self.reader.verified_single_pack(name)?;
                    rows.keys().eq(subset).then(|| (name.clone(), hash))
                })
            };
        let retained_promisor = find_retained(&promisor_selected, true);
        let retained_local = find_retained(&local_selected, false);
        let write_rev = match options.write_rev_index {
            Some(flag) => flag,
            None => write_rev_index_configured(Some(storage.repo))?,
        };
        // Stage promisor packs first so `.promisor` metadata and promisor packs
        // are always published before non-promisor packs or any retirement.
        let mut staged: Vec<StagedPack<'_>> = Vec::new();
        for (subset, retained_one, promisor) in [
            (&promisor_selected, &retained_promisor, true),
            (&local_selected, &retained_local, false),
        ] {
            if subset.is_empty() || retained_one.is_some() {
                continue;
            }
            if let Some(limit) = options.max_pack_size {
                staged.extend(StagedPack::encode_split(
                    storage,
                    &pack,
                    subset,
                    write_rev,
                    promisor,
                    limit,
                    planner_config,
                    &mut self.reader,
                )?);
            } else {
                staged.push(StagedPack::encode(
                    storage,
                    &pack,
                    subset,
                    force_recompute,
                    write_rev,
                    promisor,
                    None,
                    planner_config,
                    &mut self.reader,
                )?);
            }
        }
        let retained_packs: Vec<(Vec<u8>, Oid)> = retained_promisor
            .into_iter()
            .chain(retained_local)
            .collect();
        let total_outputs = staged.len() + retained_packs.len();
        let output = if total_outputs == 1 {
            if let Some(item) = staged.first() {
                Some((item.idx_name(), item.hash))
            } else {
                retained_packs.first().cloned()
            }
        } else {
            staged
                .iter()
                .map(|s| (s.idx_name(), s.hash, s.entries.len()))
                .chain(retained_packs.iter().map(|(name, hash)| {
                    (
                        name.clone(),
                        *hash,
                        self.packs.get(name).map_or(0, BTreeMap::len),
                    )
                }))
                .max_by_key(|(_, _, len)| *len)
                .map(|(name, hash, _)| (name, hash))
        };
        let write_midx = options.write_midx || self.midx.is_some();
        let has_kept = !self.stale.is_empty()
            || strategy.keep.is_some()
            || !strategy.keep_packs.is_empty()
            || self.packs.keys().any(|name| self.pinned(name));
        let replace = options.delete
            && (options.all || strategy.retire_only.is_some())
            && (!staged.is_empty()
                || !retained_packs.is_empty()
                || (selected.is_empty() && has_kept));
        // Compute the post-repack pack set and enforce MAX_PACKS before
        // publishing any staged split pack on disk (ADR-0003 fail-closed).
        let mut final_packs = PackInventory::new();
        for item in &staged {
            final_packs.insert(
                item.idx_name(),
                item.entries
                    .iter()
                    .map(|(&id, &(offset, _))| (id, offset))
                    .collect(),
            );
        }
        for (name, _) in &retained_packs {
            if let Some(rows) = self.packs.get(name) {
                final_packs.insert(name.clone(), rows.clone());
            }
        }
        let mut retire = Vec::new();
        for (name, rows) in &self.packs {
            if final_packs.contains_key(name) {
                continue;
            }
            if replace
                && Some(name.as_slice()) != strategy.keep
                && !strategy.keep_packs.contains(name)
                && strategy.retire_only.is_none_or(|only| only.contains(name))
                && !self.pinned(name)
                && !self.pack_files.contains_key(&sibling(name, b".mtimes"))
            {
                retire.push(name);
            } else {
                final_packs.insert(name.clone(), rows.clone());
            }
        }
        if final_packs.len() > MAX_PACKS {
            return Err(crate::store::Error::Limit("pack count").into());
        }
        if !created_pack_dir
            && (!staged.is_empty()
                || write_midx
                || options.write_bitmap
                || options.delete && !self.loose.is_empty())
        {
            storage
                .objects
                .sync_component(crate::fsx::FsyncComponent::Pack)?;
        }
        transaction.confirm_ownership()?;
        if let Some(guard) = strategy.gc {
            guard.confirm_ownership()?;
        }
        // Exclude a competing manifest writer through publication. Additive
        // packs without a manifest change only need their own locks.
        let mut midx_lock = (write_midx || replace && !self.packs.is_empty())
            .then(|| LockFile::acquire_at(&pack, MIDX, crate::fsx::FsyncComponent::PackMetadata))
            .transpose()?;
        if midx::read(&pack, MIDX, storage.hash, PACK_INDEX_LIMIT)? != self.midx {
            return Err(changed("multi-pack-index"));
        }
        self.confirm_packs(&pack)?;
        for (name, hash) in &retained_packs {
            let (_, index) = self
                .reader
                .verified_single_pack(name)
                .ok_or_else(|| changed("retained pack index"))?;
            if crate::store::pack::read_index(&pack, name, storage.hash, PACK_INDEX_LIMIT)?
                .as_deref()
                != Some(index)
            {
                return Err(changed("retained pack index"));
            }
            verify_pack_checksum(&pack, &sibling(name, b".pack"), *hash)?;
            if write_rev && !self.pack_files.contains_key(&sibling(name, b".rev")) {
                let rev = crate::store::pack::encode_reverse_from_index(storage.hash, index)?;
                publish_sidecar_at(&pack, &sibling(name, b".rev"), &rev)?;
            }
        }
        for item in &staged {
            item.publish()?;
        }
        let mut bitmap = None;
        let midx = if write_midx {
            let bytes;
            let preferred = if strategy.prefer_largest || total_outputs > 1 {
                final_packs
                    .iter()
                    .max_by_key(|(_, rows)| rows.len())
                    .map(|(name, _)| name)
            } else {
                output.as_ref().map(|(name, _)| name)
            };
            if let Some(name) = preferred.filter(|_| !roots.is_empty()) {
                let (encoded, id, layout) =
                    midx::encode_bitmapped_with_layout(storage.hash, &final_packs, name)?;
                bytes = encoded;
                if let Some(data) =
                    bitmap::encode(&storage.db, id, &layout, &roots, true, strategy.known_links)?
                {
                    let name = format!("multi-pack-index-{}.bitmap", ObjectId::from(id));
                    bitmap = Some((name.into_bytes(), data));
                }
            } else {
                bytes = midx::encode(storage.hash, &final_packs)?;
            }
            Some(bytes)
        } else {
            if total_outputs <= 1
                && final_packs.len() == 1
                && options.max_pack_size.is_none()
                && let Some((name, hash)) = output.as_ref().filter(|_| !roots.is_empty())
            {
                let pack_rows = final_packs
                    .get(name)
                    .ok_or_else(|| changed("output pack"))?;
                let layout =
                    bitmap::Layout::pack(pack_rows.iter().map(|(&id, &offset)| (id, offset)));
                if let Some(data) = bitmap::encode(
                    &storage.db,
                    *hash,
                    &layout,
                    &roots,
                    false,
                    strategy.known_links,
                )? {
                    bitmap = Some((sibling(name, b".bitmap"), data));
                }
            }
            None
        };
        let mut bitmap_lock = if let Some((name, bytes)) = &bitmap {
            let mut lock =
                LockFile::acquire_at(&pack, name, crate::fsx::FsyncComponent::PackMetadata)?;
            let old = bitmap::read(&pack, name)?;
            lock.write_all(bytes)?;
            lock.sync_content()?;
            Some((lock, old))
        } else {
            None
        };
        if let (Some(lock), Some(bytes)) = (&mut midx_lock, &midx) {
            lock.write_all(bytes)?;
            lock.sync_content()?;
        }
        transaction.confirm_ownership()?;
        if let Some(guard) = strategy.gc {
            guard.confirm_ownership()?;
        }
        failpoint("maintenance.before-midx")?;
        if midx::read(&pack, MIDX, storage.hash, PACK_INDEX_LIMIT)? != self.midx {
            return Err(changed("multi-pack-index"));
        }
        let mut publication = recovery::Publication::default();
        let midx_guard = if let Some(bytes) = &midx {
            let lock = midx_lock.ok_or_else(|| changed("multi-pack-index"))?;
            publication.publish(&pack, MIDX, lock, !self.stale.is_empty(), false)?;
            if options.delete {
                // C Git can also take this lock. Reacquire and validate the
                // new contents before unlinking any packs it might index.
                let guard =
                    LockFile::acquire_at(&pack, MIDX, crate::fsx::FsyncComponent::PackMetadata)?;
                if midx::read(&pack, MIDX, storage.hash, PACK_INDEX_LIMIT)?.as_ref() != Some(bytes)
                {
                    return Err(changed("multi-pack-index"));
                }
                Some(guard)
            } else {
                None
            }
        } else {
            midx_lock
        };
        if let Some((lock, old)) = bitmap_lock.take()
            && let Some((name, _)) = &bitmap
        {
            failpoint("maintenance.before-bitmap")?;
            if bitmap::read(&pack, name)? != old {
                return Err(changed("bitmap index"));
            }
            publication.publish(&pack, name, lock, !self.stale.is_empty(), true)?;
        }
        failpoint("maintenance.before-prune")?;
        if let Some(guard) = strategy.gc {
            guard.confirm_ownership()?;
        }
        transaction.confirm_ownership()?;
        if let Some(guard) = &midx_guard {
            guard.confirm_ownership()?;
        }
        if options.delete && !self.loose.is_empty() {
            // The verified pack was synced and its index has been published.
            // Reload the inventory before unlinking any loose names.
            let mut read = ReadSession::new(&storage.db);
            let visible = read.pack_inventory(false)?;
            if final_packs
                .iter()
                .any(|(name, rows)| visible.get(name) != Some(rows))
            {
                return Err(changed("published pack inventory"));
            }
            drop(visible);
            // Every unlink is synced before any superseded pack is retired.
            storage.unlink_loose(
                self.loose
                    .iter()
                    .map(|(&id, &meta)| (id, meta))
                    .filter(|(id, _)| prune(*id) && (selected.contains(id) || self.is_packed(id))),
                "maintenance.loose-pruned",
                |id, path, meta| {
                    if !unchanged_loose(storage, path, meta)? {
                        return Ok(false);
                    }
                    // Validate the replacement and object identity even
                    // when this is a duplicate of an older pack.
                    // Never accept an alternate copy as proof that the
                    // local loose object is redundant.
                    read.read_packed_local(id)?;
                    Ok(true)
                },
            )?;
        }
        self.retire_packs(storage, &pack, &final_packs, retire, false, || {
            transaction.confirm_ownership()?;
            publication.confirm(&pack)?;
            if !self.stale.is_empty() && midx.is_none() {
                check_file(&pack, MIDX, None)?;
            }
            if let Some(guard) = &midx_guard {
                guard.confirm_ownership()?;
            }
            if let Some(guard) = strategy.gc {
                guard.confirm_ownership()?;
            }
            Ok(())
        })?;
        update_planned_packs_after_repack(
            &storage.objects,
            storage.hash,
            full_repack,
            planner_policy,
            force_recompute,
            options.max_pack_size.is_some(),
            &eligible_packs,
            &self.pack_files,
            self.loose.len(),
            self.loose.values().map(|m| m.len).sum(),
            selected.len(),
            &planned_packs,
            &final_packs,
            &staged,
        );
        Ok(())
    }

    /// Repack reachable objects into a normal pack and unreachable objects into
    /// a separate cruft pack with `.mtimes` v1. Supersedes existing cruft packs
    /// when `options.delete` is set.
    pub(super) fn run_cruft(
        mut self,
        storage: &Storage<'_>,
        options: RepackOptions,
        reachable_selected: &BTreeSet<Oid>,
        cutoff: Option<u32>,
        strategy: PackStrategy<'_>,
        prune_expired_loose: bool,
    ) -> Result<(), Error> {
        let mut kept_pack_ids = BTreeSet::new();
        for (name, rows) in &self.packs {
            if self.pinned(name)
                || Some(name.as_slice()) == strategy.keep
                || strategy.keep_packs.contains(name)
            {
                kept_pack_ids.extend(rows.keys().copied());
            }
        }
        let shallow = storage.graph_policy()?;
        let computed_promisor = if self.has_promisor_packs() && strategy.promisor_present.is_none()
        {
            Some(self.promisor_closure(storage, &shallow)?.present)
        } else {
            None
        };
        let promisor_present = strategy.promisor_present.or(computed_promisor.as_ref());
        // Keep eligible `.promisor` pack objects and reachable lazily-fetched
        // promisor descendants in the repacked `.promisor` pack, never in the
        // non-promisor or `.mtimes` cruft pack.
        let mut promisor_selected: BTreeSet<Oid> = BTreeSet::new();
        if let Some(promisor_present) = promisor_present {
            for (name, rows) in &self.packs {
                if self.is_promisor(name)
                    && !self.pinned(name)
                    && Some(name.as_slice()) != strategy.keep
                    && !strategy.keep_packs.contains(name)
                    && !self.pack_files.contains_key(&sibling(name, b".mtimes"))
                {
                    promisor_selected.extend(rows.keys().copied());
                }
            }
            for &id in reachable_selected {
                if promisor_present.contains(&id) && !kept_pack_ids.contains(&id) {
                    promisor_selected.insert(id);
                }
            }
        }
        let main_selected: BTreeSet<Oid> = reachable_selected
            .iter()
            .copied()
            .filter(|id| !promisor_selected.contains(id))
            .collect();

        // Gather all local unreachable non-promisor candidates and their newest
        // mtime from loose files, existing cruft `.mtimes`, and retiring `.pack`
        // files.
        let mut cruft_mtimes: BTreeMap<Oid, u32> = BTreeMap::new();
        for (&oid, meta) in &self.loose {
            if !reachable_selected.contains(&oid)
                && !promisor_selected.contains(&oid)
                && !kept_pack_ids.contains(&oid)
            {
                let ts = mtime_u32(meta.mtime.0);
                cruft_mtimes
                    .entry(oid)
                    .and_modify(|prev| *prev = (*prev).max(ts))
                    .or_insert(ts);
            }
        }
        let pack_dir_opt = if storage.objects.lstat(b"pack")?.is_some() {
            Some(storage.objects.sub(b"pack")?)
        } else {
            None
        };
        for (name, rows) in &self.packs {
            if self.pinned(name)
                || self.is_promisor(name)
                || Some(name.as_slice()) == strategy.keep
                || strategy.keep_packs.contains(name)
            {
                continue;
            }
            let existing_mtimes = pack_dir_opt
                .as_ref()
                .map(|dir| crate::store::pack::read_mtimes(dir, name, storage.hash))
                .transpose()?
                .flatten();
            let fallback_ts = self
                .pack_files
                .get(&sibling(name, b".pack"))
                .map_or(0, |meta| mtime_u32(meta.mtime.0));
            for &oid in rows.keys() {
                if reachable_selected.contains(&oid)
                    || promisor_selected.contains(&oid)
                    || kept_pack_ids.contains(&oid)
                {
                    continue;
                }
                let ts = existing_mtimes
                    .as_ref()
                    .and_then(|map| map.get(&oid).copied())
                    .unwrap_or(fallback_ts);
                cruft_mtimes
                    .entry(oid)
                    .and_modify(|prev| *prev = (*prev).max(ts))
                    .or_insert(ts);
            }
        }

        let mut expired_ids = BTreeSet::new();
        if let Some(cutoff) = cutoff {
            let before: BTreeSet<Oid> = cruft_mtimes.keys().copied().collect();
            // Protect transfers and retained packs alike. A dependency
            // can cross a pin boundary before reaching an expirable object.
            let protected = self
                .stale
                .keys()
                .flat_map(|name| self.packs[name].keys().copied())
                .filter(|id| !reachable_selected.contains(id) && !promisor_selected.contains(id))
                .chain(kept_pack_ids.iter().copied());
            filter_cruft_by_expiration(
                storage.hash,
                &mut self.reader,
                &mut cruft_mtimes,
                cutoff,
                protected,
            )?;
            expired_ids = before
                .into_iter()
                .filter(|id| !cruft_mtimes.contains_key(id))
                .collect();
        }
        let cruft_selected: BTreeSet<Oid> = cruft_mtimes.keys().copied().collect();

        if main_selected.len() + promisor_selected.len() + cruft_selected.len() > MAX_OBJECTS {
            return Err(crate::store::Error::Limit("repack object count").into());
        }
        if main_selected.is_empty()
            && promisor_selected.is_empty()
            && cruft_selected.is_empty()
            && self.packs.is_empty()
        {
            if options.delete && prune_expired_loose && !expired_ids.is_empty() {
                let transaction =
                    crate::write::Advisory::acquire(&storage.objects, b"rgit-maintenance")?;
                transaction.confirm_ownership()?;
                if let Some(guard) = strategy.gc {
                    guard.confirm_ownership()?;
                }
                self.prune_expired_loose_files(storage, &expired_ids)?;
            }
            return Ok(());
        }

        let planner_policy = resolve_repack_planner_policy(storage.repo)?;
        let planner_config = resolve_planner_config(storage.repo)?;
        let eligible_packs: BTreeSet<Vec<u8>> = self
            .packs
            .keys()
            .filter(|name| {
                Some(name.as_slice()) != strategy.keep
                    && !strategy.keep_packs.contains(*name)
                    && !self.pinned(name)
                    && !self.pack_files.contains_key(&sibling(name, b".mtimes"))
            })
            .cloned()
            .collect();
        let full_repack = options.all && strategy.retire_only.is_none();
        let planned_packs = load_planned_packs(&storage.objects, storage.hash);
        let planned_ids: BTreeSet<Oid> = planned_packs.keys().copied().collect();
        let explicit_recompute = strategy.aggressive || options.no_reuse_delta;
        let auto_promote = if explicit_recompute
            || !full_repack
            || (main_selected.is_empty() && promisor_selected.is_empty())
        {
            record_bloat_telemetry(crate::store::pack::PackBloatReport::default(), false);
            false
        } else {
            match planner_policy.mode {
                RepackPlannerMode::Legacy => {
                    record_bloat_telemetry(crate::store::pack::PackBloatReport::default(), false);
                    false
                }
                RepackPlannerMode::Hierarchical => {
                    record_bloat_telemetry(crate::store::pack::PackBloatReport::default(), true);
                    true
                }
                RepackPlannerMode::Auto => {
                    let report = self
                        .reader
                        .inspect_pack_bloat(&eligible_packs, &planned_ids)?;
                    let promote = report.should_promote(planner_policy.auto_bloat_min_bytes);
                    record_bloat_telemetry(report, promote);
                    promote
                }
            }
        };
        let force_recompute = explicit_recompute || auto_promote;
        // `staged_cruft` calls `StagedPack::encode(..., force_recompute, ...)` even
        // when `options.max_pack_size.is_some()` splits `staged_main`, so verify the
        // opened catalog whenever reuse may execute for either pack.
        if !force_recompute && (options.max_pack_size.is_none() || !cruft_selected.is_empty()) {
            self.reader.ensure_inventory_verified()?;
        }
        let roots = if options.write_bitmap && shallow.is_empty() {
            storage
                .refs()?
                .into_iter()
                .map(|(oid, _)| oid)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let write_rev = match options.write_rev_index {
            Some(flag) => flag,
            None => write_rev_index_configured(Some(storage.repo))?,
        };
        let transaction = crate::write::Advisory::acquire(&storage.objects, b"rgit-maintenance")?;
        repack_policy(
            storage,
            !options.all && !options.write_midx && strategy.retire_only.is_none(),
        )?;
        let created_pack_dir = storage.objects.mkdir(b"pack")?;
        if created_pack_dir {
            storage
                .objects
                .sync_component(crate::fsx::FsyncComponent::Pack)?;
        }
        let pack = storage.objects.sub(b"pack")?;
        self.confirm_packs(&pack)?;

        let mut staged_main: Vec<StagedPack<'_>> = Vec::new();
        for (subset, promisor) in [(&promisor_selected, true), (&main_selected, false)] {
            if subset.is_empty() {
                continue;
            }
            if let Some(limit) = options.max_pack_size {
                staged_main.extend(StagedPack::encode_split(
                    storage,
                    &pack,
                    subset,
                    write_rev,
                    promisor,
                    limit,
                    planner_config,
                    &mut self.reader,
                )?);
            } else {
                staged_main.push(StagedPack::encode(
                    storage,
                    &pack,
                    subset,
                    force_recompute,
                    write_rev,
                    promisor,
                    None,
                    planner_config,
                    &mut self.reader,
                )?);
            }
        }
        let staged_cruft = if cruft_selected.is_empty() {
            None
        } else {
            Some(StagedPack::encode(
                storage,
                &pack,
                &cruft_selected,
                force_recompute,
                write_rev,
                false,
                Some(&cruft_mtimes),
                planner_config,
                &mut self.reader,
            )?)
        };

        let mut final_packs = self.packs.clone();
        let main_idxs: BTreeSet<Vec<u8>> = staged_main.iter().map(StagedPack::idx_name).collect();
        let cruft_idx = staged_cruft.as_ref().map(StagedPack::idx_name);
        for staged in &staged_main {
            final_packs.insert(
                staged.idx_name(),
                staged
                    .entries
                    .iter()
                    .map(|(&id, &(offset, _))| (id, offset))
                    .collect(),
            );
        }
        if let Some(staged) = &staged_cruft {
            final_packs.insert(
                staged.idx_name(),
                staged
                    .entries
                    .iter()
                    .map(|(&id, &(offset, _))| (id, offset))
                    .collect(),
            );
        }
        let mut retire = Vec::new();
        if options.delete {
            for name in self.packs.keys() {
                if !main_idxs.contains(name)
                    && cruft_idx.as_ref() != Some(name)
                    && Some(name.as_slice()) != strategy.keep
                    && !strategy.keep_packs.contains(name)
                    && !self.pinned(name)
                {
                    final_packs.remove(name);
                    retire.push(name);
                }
            }
        }
        if final_packs.len() > MAX_PACKS {
            return Err(crate::store::Error::Limit("pack count").into());
        }

        let main_output = staged_main
            .iter()
            .max_by_key(|s| s.entries.len())
            .map(|s| (s.idx_name(), s.hash));
        let mut bitmap = None;
        let midx = if (options.write_midx || self.midx.is_some()) && !final_packs.is_empty() {
            let preferred = main_output.as_ref().map(|(name, _)| name);
            let bytes = if let Some(name) = preferred.filter(|_| !roots.is_empty()) {
                let (encoded, id, layout) =
                    midx::encode_bitmapped_with_layout(storage.hash, &final_packs, name)?;
                if let Some(data) =
                    bitmap::encode(&storage.db, id, &layout, &roots, true, strategy.known_links)?
                {
                    let name = format!("multi-pack-index-{}.bitmap", ObjectId::from(id));
                    bitmap = Some((name.into_bytes(), data));
                }
                encoded
            } else {
                midx::encode(storage.hash, &final_packs)?
            };
            Some(bytes)
        } else {
            if staged_main.len() <= 1
                && final_packs.len() == 1
                && options.max_pack_size.is_none()
                && let Some((name, hash)) = main_output.as_ref().filter(|_| !roots.is_empty())
            {
                let pack_rows = final_packs
                    .get(name)
                    .ok_or_else(|| changed("output pack"))?;
                let layout =
                    bitmap::Layout::pack(pack_rows.iter().map(|(&id, &offset)| (id, offset)));
                if let Some(data) = bitmap::encode(
                    &storage.db,
                    *hash,
                    &layout,
                    &roots,
                    false,
                    strategy.known_links,
                )? {
                    bitmap = Some((sibling(name, b".bitmap"), data));
                }
            }
            None
        };

        let mut bitmap_lock = if let Some((name, bytes)) = &bitmap {
            let mut lock =
                LockFile::acquire_at(&pack, name, crate::fsx::FsyncComponent::PackMetadata)?;
            let old = bitmap::read(&pack, name)?;
            lock.write_all(bytes)?;
            lock.sync_content()?;
            Some((lock, old))
        } else {
            None
        };
        if !created_pack_dir
            && (!staged_main.is_empty()
                || staged_cruft.is_some()
                || midx.is_some()
                || bitmap.is_some()
                || options.delete && !self.loose.is_empty())
        {
            storage
                .objects
                .sync_component(crate::fsx::FsyncComponent::Pack)?;
        }
        transaction.confirm_ownership()?;
        if let Some(guard) = strategy.gc {
            guard.confirm_ownership()?;
        }
        // An additive pack without a manifest change needs only its own
        // publication locks. Retirement must exclude Git's MIDX writer.
        let mut midx_lock = (midx.is_some() || !retire.is_empty() || !self.stale.is_empty())
            .then(|| LockFile::acquire_at(&pack, MIDX, crate::fsx::FsyncComponent::PackMetadata))
            .transpose()?;
        if midx::read(&pack, MIDX, storage.hash, PACK_INDEX_LIMIT)? != self.midx {
            return Err(changed("multi-pack-index"));
        }
        self.confirm_packs(&pack)?;
        if let (Some(lock), Some(bytes)) = (&mut midx_lock, &midx) {
            lock.write_all(bytes)?;
            lock.sync_content()?;
        }

        for staged in &staged_main {
            staged.publish()?;
        }
        if let Some(staged) = &staged_cruft {
            staged.publish()?;
        }
        let mut publication = recovery::Publication::default();
        if let Some((lock, old)) = bitmap_lock.take()
            && let Some((name, _)) = &bitmap
        {
            failpoint("maintenance.before-bitmap")?;
            if bitmap::read(&pack, name)? != old {
                return Err(changed("bitmap index"));
            }
            publication.publish(&pack, name, lock, !self.stale.is_empty(), true)?;
        }
        failpoint("maintenance.before-midx")?;
        if midx::read(&pack, MIDX, storage.hash, PACK_INDEX_LIMIT)? != self.midx {
            return Err(changed("multi-pack-index"));
        }
        let midx_guard = if let Some(bytes) = &midx {
            let lock = midx_lock.ok_or_else(|| changed("multi-pack-index"))?;
            publication.publish(&pack, MIDX, lock, !self.stale.is_empty(), false)?;
            if options.delete {
                let guard =
                    LockFile::acquire_at(&pack, MIDX, crate::fsx::FsyncComponent::PackMetadata)?;
                if midx::read(&pack, MIDX, storage.hash, PACK_INDEX_LIMIT)?.as_ref() != Some(bytes)
                {
                    return Err(changed("multi-pack-index"));
                }
                Some(guard)
            } else {
                None
            }
        } else {
            midx_lock
        };
        failpoint("maintenance.before-prune")?;
        if let Some(guard) = strategy.gc {
            guard.confirm_ownership()?;
        }
        self.retire_packs(storage, &pack, &final_packs, retire, true, || {
            transaction.confirm_ownership()?;
            publication.confirm(&pack)?;
            if !self.stale.is_empty() && midx.is_none() {
                check_file(&pack, MIDX, None)?;
            }
            if let Some(guard) = &midx_guard {
                guard.confirm_ownership()?;
            }
            if let Some(guard) = strategy.gc {
                guard.confirm_ownership()?;
            }
            Ok(())
        })?;
        drop(midx_guard);
        if let Some(guard) = strategy.gc {
            guard.confirm_ownership()?;
        }
        if options.delete && !self.loose.is_empty() {
            let mut read = ReadSession::new(&storage.db);
            read.pack_inventory(false)?;
            storage.unlink_loose(
                self.loose
                    .iter()
                    .map(|(&id, &meta)| (id, meta))
                    .filter(|(id, _)| {
                        reachable_selected.contains(id)
                            || promisor_selected.contains(id)
                            || cruft_selected.contains(id)
                            || kept_pack_ids.contains(id)
                    }),
                "maintenance.loose-pruned",
                |id, path, meta| {
                    if !unchanged_loose(storage, path, meta)? {
                        return Ok(false);
                    }
                    read.read_packed_local(id)?;
                    Ok(true)
                },
            )?;
            if prune_expired_loose && !expired_ids.is_empty() {
                self.prune_expired_loose_files(storage, &expired_ids)?;
            }
        }
        update_planned_packs_after_repack(
            &storage.objects,
            storage.hash,
            full_repack,
            planner_policy,
            force_recompute,
            options.max_pack_size.is_some(),
            &eligible_packs,
            &self.pack_files,
            self.loose.len(),
            self.loose.values().map(|m| m.len).sum(),
            reachable_selected.len(),
            &planned_packs,
            &final_packs,
            &staged_main,
        );
        Ok(())
    }

    fn prune_expired_loose_files(
        &self,
        storage: &Storage<'_>,
        expired_ids: &BTreeSet<Oid>,
    ) -> Result<(), Error> {
        storage.unlink_loose(
            self.loose
                .iter()
                .map(|(&id, &meta)| (id, meta))
                .filter(|(id, _)| expired_ids.contains(id)),
            "maintenance.loose-pruned",
            |_, path, meta| unchanged_loose(storage, path, meta),
        )?;
        Ok(())
    }

    pub(super) fn non_cruft_packed_ids(&self) -> BTreeSet<Oid> {
        self.packs
            .iter()
            .filter(|(name, _)| !self.pack_files.contains_key(&sibling(name, b".mtimes")))
            .flat_map(|(_, rows)| rows.keys().copied())
            .collect()
    }

    pub(super) fn kept_pack_ids(&self) -> BTreeSet<Oid> {
        self.packs
            .iter()
            .filter(|(name, _)| self.pinned(name))
            .flat_map(|(_, rows)| rows.keys().copied())
            .collect()
    }

    pub(super) fn unexpired_packed_ids(&self, cutoff: (i64, u32)) -> BTreeSet<Oid> {
        self.packs
            .iter()
            .filter(|(name, _)| {
                !self.pack_files.contains_key(&sibling(name, b".mtimes"))
                    && self
                        .pack_files
                        .get(&sibling(name, b".pack"))
                        .is_some_and(|meta| meta.mtime >= cutoff)
            })
            .flat_map(|(_, rows)| rows.keys().copied())
            .collect()
    }

    pub(super) fn pack_count(&self) -> usize {
        self.packs.keys().filter(|name| !self.pinned(name)).count()
    }

    pub(super) fn largest_pack(&self) -> Option<Vec<u8>> {
        self.packs
            .iter()
            .filter(|(name, _)| !self.pack_files.contains_key(&sibling(name, b".mtimes")))
            .max_by_key(|(name, _)| {
                self.pack_files
                    .get(&sibling(name, b".pack"))
                    .map(|meta| meta.len)
            })
            .map(|(name, _)| name.clone())
    }

    pub(super) fn exclude_pack(&self, selected: &mut BTreeSet<Oid>, keep: Option<&[u8]>) {
        if let Some(rows) = keep.and_then(|name| self.packs.get(name)) {
            selected.retain(|id| !rows.contains_key(id));
        }
    }

    fn geometric_batch_excluding(
        &self,
        factor: u64,
        keep_packs: &BTreeSet<Vec<u8>>,
    ) -> (BTreeSet<Vec<u8>>, BTreeSet<Oid>) {
        let mut candidates: Vec<_> = self
            .packs
            .iter()
            .filter(|(name, _)| {
                !keep_packs.contains(*name)
                    && !self.pinned(name)
                    && !self.is_promisor(name)
                    && !self.pack_files.contains_key(&sibling(name, b".mtimes"))
            })
            .collect();
        candidates.sort_by_key(|(_, rows)| rows.len());
        let multiplier = u128::from(factor);
        let mut split = candidates
            .windows(2)
            .rposition(|pair| (pair[1].1.len() as u128) < (pair[0].1.len() as u128) * multiplier)
            .map_or(0, |index| index + 2);
        let mut combined = candidates[..split]
            .iter()
            .map(|(_, rows)| rows.len() as u128)
            .sum::<u128>();
        // Rolling up a prefix changes its count. Grow it until the next
        // pack is large enough relative to the combined prefix.
        for (_, rows) in &candidates[split..] {
            let count = rows.len() as u128;
            if count >= combined.saturating_mul(multiplier) {
                break;
            }
            combined += count;
            split += 1;
        }
        let batch = &candidates[..split];
        (
            batch.iter().map(|(name, _)| (*name).clone()).collect(),
            batch
                .iter()
                .flat_map(|(_, rows)| rows.keys().copied())
                .collect(),
        )
    }

    pub(super) fn incremental_batch(&self) -> (BTreeSet<Vec<u8>>, BTreeSet<Oid>) {
        let mut candidates: Vec<_> = self
            .packs
            .iter()
            .filter(|(name, _)| {
                !self.pinned(name)
                    && !self.is_promisor(name)
                    && !self.pack_files.contains_key(&sibling(name, b".mtimes"))
            })
            .collect();
        if candidates.len() < 2 {
            return (BTreeSet::new(), BTreeSet::new());
        }
        candidates.sort_by_key(|(name, _)| {
            self.pack_files
                .get(&sibling(name, b".pack"))
                .map(|meta| meta.len)
        });
        let mut names = BTreeSet::new();
        let mut ids = BTreeSet::new();
        for (name, rows) in candidates.into_iter().take(2) {
            names.insert(name.clone());
            ids.extend(rows.keys().copied());
        }
        (names, ids)
    }

    pub(super) fn unindexed_packs(&self, hash: rgit_kernel::oid::HashKind) -> Result<usize, Error> {
        let Some(bytes) = &self.midx else {
            return Ok(self.packs.len());
        };
        let index = midx::Midx::parse(hash, bytes.clone(), MAX_PACKS)?;
        Ok(self
            .packs
            .keys()
            .filter(|name| !index.pack_names().contains(name))
            .count())
    }

    fn confirm_packs(&self, pack: &Anchor) -> Result<(), Error> {
        for name in self.reader.rebuilt_indexes() {
            check_file(pack, name, None)?;
        }
        for (name, &meta) in &self.pack_files {
            check_file(pack, name, Some(meta))?;
        }
        Ok(())
    }

    fn retire_pack(
        &self,
        pack: &Anchor,
        name: &[u8],
        include_cruft: bool,
        lock: &LockFile<'_>,
    ) -> Result<(), Error> {
        if pack.lstat(&sibling(name, b".keep"))?.is_some()
            || (!include_cruft && pack.lstat(&sibling(name, b".mtimes"))?.is_some())
        {
            return Ok(());
        }
        let data = sibling(name, b".pack");
        check_file(pack, &data, self.pack_files.get(&data).copied())?;
        check_file(pack, name, self.pack_files.get(name).copied())?;
        lock.confirm_ownership()?;
        if self.pack_files.contains_key(name) {
            unlink_in(pack, b"pack", name)?;
            sync_dir(pack, b"pack", crate::fsx::FsyncComponent::Pack)?;
            failpoint("maintenance.old-index-removed")?;
        }
        check_file(pack, &data, self.pack_files.get(&data).copied())?;
        unlink_in(pack, b"pack", &data)?;
        let sidecars: &[&[u8]] = if include_cruft {
            &[b".rev", b".bitmap", b".mtimes", b".promisor"]
        } else {
            &[b".rev", b".bitmap", b".promisor"]
        };
        for ext in sidecars {
            let sidecar = sibling(name, ext);
            if let Some(&meta) = self.pack_files.get(&sidecar) {
                check_file(pack, &sidecar, Some(meta))?;
                unlink_in(pack, b"pack", &sidecar)?;
            }
        }
        sync_dir(pack, b"pack", crate::fsx::FsyncComponent::Pack)
    }
}

fn repack_policy(storage: &Storage<'_>, allow_incremental_midx: bool) -> Result<(), Error> {
    if !allow_incremental_midx {
        return storage.pack_policy(true);
    }
    Ok(())
}

/// A loose name another writer replaced or removed is no longer ours to retire.
fn unchanged_loose(storage: &Storage<'_>, path: &[u8], meta: Meta) -> Result<bool, Error> {
    Ok(matches!(meta.kind, Kind::File { .. }) && storage.objects.lstat(path)? == Some(meta))
}

fn sibling(index: &[u8], extension: &[u8]) -> Vec<u8> {
    [&index[..index.len() - 4], extension].concat()
}

struct TempPack<'a> {
    dir: &'a Anchor,
    name: Vec<u8>,
    id: crate::fsx::FileId,
    staging: Anchor,
}

impl Drop for TempPack<'_> {
    fn drop(&mut self) {
        let _ = self.staging.unlink(PLAN_SPILL_FILE);
        if self
            .staging
            .lstat(b"pack")
            .is_ok_and(|meta| meta.is_some_and(|m| m.id == self.id))
        {
            let _ = self.staging.unlink(b"pack");
        }
        if let Ok(id) = self.staging.id()
            && self
                .dir
                .lstat(&self.name)
                .is_ok_and(|m| m.is_some_and(|m| m.id == id))
        {
            let _ = self.dir.rmdir(&self.name);
        }
    }
}

struct TempPlanDir<'a> {
    dir: &'a Anchor,
    name: Vec<u8>,
    staging: Anchor,
}

impl<'a> TempPlanDir<'a> {
    fn create(pack: &'a Anchor) -> Result<Self, Error> {
        let name = format!(".rgit-plan-{}", unique_suffix()).into_bytes();
        if !pack.mkdir(&name)? {
            return Err(changed("staged plan directory"));
        }
        let staging = pack.sub(&name)?;
        Ok(Self {
            dir: pack,
            name,
            staging,
        })
    }
}

impl Drop for TempPlanDir<'_> {
    fn drop(&mut self) {
        let _ = self.staging.unlink(PLAN_SPILL_FILE);
        if let Ok(id) = self.staging.id()
            && self
                .dir
                .lstat(&self.name)
                .is_ok_and(|m| m.is_some_and(|m| m.id == id))
        {
            let _ = self.dir.rmdir(&self.name);
        }
    }
}

struct StagedPack<'a> {
    temp: TempPack<'a>,
    synced: Meta,
    hash: Oid,
    entries: BTreeMap<Oid, (u64, u32)>,
    index: Vec<u8>,
    reverse: Option<Vec<u8>>,
    mtimes: Option<Vec<u8>>,
    promisor: bool,
}

impl<'a> StagedPack<'a> {
    #[allow(clippy::too_many_arguments)]
    fn encode(
        storage: &Storage<'_>,
        pack: &'a Anchor,
        selected: &BTreeSet<Oid>,
        force_recompute: bool,
        write_rev: bool,
        promisor: bool,
        cruft_mtimes: Option<&BTreeMap<Oid, u32>>,
        planner_config: PlannerConfig,
        read: &mut ReadSession<&ObjectDatabase>,
    ) -> Result<Self, Error> {
        let name = format!(".rgit-pack-{}", unique_suffix()).into_bytes();
        if !pack.mkdir(&name)? {
            return Err(changed("staged pack directory"));
        }
        let staging = pack.sub(&name)?;
        let mut file = staging.create_new(b"pack", 0o600)?;
        let id = crate::fsx::file_id(&file)?;
        let temp = TempPack {
            dir: pack,
            staging,
            name,
            id,
        };
        let stream = PackStream::start(
            BufWriter::with_capacity(128 * 1024, &mut file),
            storage.hash,
            selected.len(),
        )?;
        let mut writer = PackWriter::new(stream, u64::MAX).with_aggressive_window(force_recompute);
        let reused = if force_recompute {
            BTreeSet::new()
        } else {
            read.reuse_pack_records(selected, &mut writer)?
        };
        let remaining: Vec<Oid> = selected.difference(&reused).copied().collect();
        if remaining.len() >= 2 {
            let mut writer = writer.with_compression(6);
            let head_oid = storage.repo.inner.head_id().ok().flatten();
            let ref_tips = if remaining.len() < selected.len() {
                collect_commit_ref_tips(storage)
            } else {
                Vec::new()
            };
            write_planned_pack(
                &mut writer,
                read,
                &temp.staging,
                storage.hash,
                selected,
                remaining,
                head_oid,
                &ref_tips,
                planner_config,
            )?;
            let (stream, offset, entries) = writer.finish()?;
            let hash = stream.finish()?;
            crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
            drop(file);
            let (_, observed) = temp.staging.open_read(b"pack")?;
            if observed.id != id || observed.len != offset + storage.hash.byte_len() as u64 {
                return Err(changed("staged pack"));
            }
            failpoint("maintenance.temp-pack-synced")?;
            let index = encode_index(hash, &entries)?;
            let reverse = write_rev
                .then(|| crate::store::pack::encode_reverse(hash, &entries))
                .transpose()?;
            let mtimes = cruft_mtimes
                .map(|times| crate::store::pack::encode_mtimes(hash, &entries, times))
                .transpose()?;
            return Ok(Self {
                temp,
                synced: observed,
                hash,
                entries,
                index,
                reverse,
                mtimes,
                promisor,
            });
        }
        for oid in remaining {
            writer.add(oid, read.read(oid)?)?;
        }
        let (stream, offset, entries) = writer.finish()?;
        let hash = stream.finish()?;
        crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
        drop(file);
        let (_, observed) = temp.staging.open_read(b"pack")?;
        if observed.id != id || observed.len != offset + storage.hash.byte_len() as u64 {
            return Err(changed("staged pack"));
        }
        failpoint("maintenance.temp-pack-synced")?;
        let index = encode_index(hash, &entries)?;
        let reverse = write_rev
            .then(|| crate::store::pack::encode_reverse(hash, &entries))
            .transpose()?;
        let mtimes = cruft_mtimes
            .map(|times| crate::store::pack::encode_mtimes(hash, &entries, times))
            .transpose()?;
        Ok(Self {
            temp,
            synced: observed,
            hash,
            entries,
            index,
            reverse,
            mtimes,
            promisor,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_split(
        storage: &Storage<'_>,
        pack: &'a Anchor,
        selected: &BTreeSet<Oid>,
        write_rev: bool,
        promisor: bool,
        max_pack_size: u64,
        planner_config: PlannerConfig,
        read: &mut ReadSession<&ObjectDatabase>,
    ) -> Result<Vec<Self>, Error> {
        struct OpenSplit<'a> {
            temp: TempPack<'a>,
            file: BufWriter<std::fs::File>,
            offset: u64,
            entries: BTreeMap<Oid, (u64, u32)>,
        }

        impl<'a> OpenSplit<'a> {
            fn start(pack: &'a Anchor) -> Result<Self, Error> {
                let name = format!(".rgit-pack-{}", unique_suffix()).into_bytes();
                if !pack.mkdir(&name)? {
                    return Err(changed("staged pack directory"));
                }
                let staging = pack.sub(&name)?;
                let file = staging.create_new(b"pack", 0o600)?;
                let id = crate::fsx::file_id(&file)?;
                let mut writer = BufWriter::with_capacity(128 * 1024, file);
                writer.write_all(HEADER)?;
                writer.write_all(&[0u8; 4])?;
                Ok(Self {
                    temp: TempPack {
                        dir: pack,
                        staging,
                        name,
                        id,
                    },
                    file: writer,
                    offset: 12,
                    entries: BTreeMap::new(),
                })
            }

            fn finish(
                self,
                storage: &Storage<'_>,
                write_rev: bool,
                promisor: bool,
            ) -> Result<StagedPack<'a>, Error> {
                let count = u32::try_from(self.entries.len())
                    .map_err(|_| crate::store::Error::Limit("repack object count"))?;
                let mut file = self.file.into_inner().map_err(|err| err.into_error())?;
                file.seek(SeekFrom::Start(8))?;
                file.write_all(&count.to_be_bytes())?;
                file.flush()?;
                let (mut reader, pre_meta) = self.temp.staging.open_read(b"pack")?;
                if pre_meta.id != self.temp.id || pre_meta.len != self.offset {
                    return Err(changed("staged pack"));
                }
                let hash = loose::checksum(storage.hash, (&mut reader).take(self.offset))?;
                drop(reader);
                file.seek(SeekFrom::Start(self.offset))?;
                file.write_all(hash.as_bytes())?;
                crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
                drop(file);
                let (_, observed) = self.temp.staging.open_read(b"pack")?;
                if observed.id != self.temp.id
                    || observed.len != self.offset + storage.hash.byte_len() as u64
                {
                    return Err(changed("staged pack"));
                }
                failpoint("maintenance.temp-pack-synced")?;
                let index = encode_index(hash, &self.entries)?;
                let reverse = write_rev
                    .then(|| crate::store::pack::encode_reverse(hash, &self.entries))
                    .transpose()?;
                Ok(StagedPack {
                    temp: self.temp,
                    synced: observed,
                    hash,
                    entries: self.entries,
                    index,
                    reverse,
                    mtimes: None,
                    promisor,
                })
            }
        }

        let remaining: Vec<Oid> = selected.iter().copied().collect();
        if remaining.is_empty() {
            return Ok(Vec::new());
        }
        let plan_dir = TempPlanDir::create(pack)?;
        let head_oid = storage.repo.inner.head_id().ok().flatten();
        let mut planned = PlannedPack::build(
            read,
            &plan_dir.staging,
            storage.hash,
            selected,
            remaining,
            head_oid,
            &[],
            planner_config,
        )?;
        let mut staged: Vec<Self> = Vec::new();
        let staged_count = std::cell::Cell::new(0usize);
        planned.emit_split(
            read,
            storage.hash,
            max_pack_size,
            || {
                if staged_count.get() >= MAX_PACKS {
                    return Err(crate::store::Error::Limit("pack count").into());
                }
                OpenSplit::start(pack)
            },
            |open, oid, header, payload| {
                crate::store::count_work(|work| work.packed_objects += 1);
                let start = open.offset;
                let mut crc = crc32fast::Hasher::new();
                crc.update(header);
                crc.update(payload);
                open.file.write_all(header)?;
                open.file.write_all(payload)?;
                let record_len = (header.len() + payload.len()) as u64;
                open.offset = open
                    .offset
                    .checked_add(record_len)
                    .ok_or(crate::store::Error::Limit("pack size"))?;
                open.entries.insert(oid, (start, crc.finalize()));
                Ok(start)
            },
            |open, oid, header, payload_len, stream_payload| {
                crate::store::count_work(|work| work.packed_objects += 1);
                let start = open.offset;
                let record_len = (header.len() as u64)
                    .checked_add(payload_len)
                    .ok_or(crate::store::Error::Limit("pack size"))?;
                let next_offset = open
                    .offset
                    .checked_add(record_len)
                    .ok_or(crate::store::Error::Limit("pack size"))?;
                let mut crc = crc32fast::Hasher::new();
                crc.update(header);
                open.file.write_all(header)?;
                struct SplitStreamSink<'a, W> {
                    output: &'a mut W,
                    crc: &'a mut crc32fast::Hasher,
                    written: u64,
                    expected: u64,
                }
                impl<W: std::io::Write> std::io::Write for SplitStreamSink<'_, W> {
                    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                        let next = self.written.checked_add(buf.len() as u64).ok_or_else(|| {
                            std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "streamed split payload overflow",
                            )
                        })?;
                        if next > self.expected {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "streamed split payload exceeded declared length",
                            ));
                        }
                        self.output.write_all(buf)?;
                        self.crc.update(buf);
                        self.written = next;
                        Ok(buf.len())
                    }
                    fn flush(&mut self) -> std::io::Result<()> {
                        self.output.flush()
                    }
                }
                let written = {
                    let mut sink = SplitStreamSink {
                        output: &mut open.file,
                        crc: &mut crc,
                        written: 0,
                        expected: payload_len,
                    };
                    stream_payload(&mut sink)?;
                    sink.written
                };
                if written != payload_len {
                    return Err(
                        crate::store::Error::Malformed("streamed split pack entry length").into(),
                    );
                }
                open.offset = next_offset;
                open.entries.insert(oid, (start, crc.finalize()));
                Ok(start)
            },
            |open| {
                let item = open.finish(storage, write_rev, promisor)?;
                staged.push(item);
                staged_count.set(staged.len());
                failpoint("maintenance.split-pack-staged")?;
                Ok(())
            },
        )?;
        drop(planned);
        drop(plan_dir);
        Ok(staged)
    }

    fn idx_name(&self) -> Vec<u8> {
        format!("pack-{}.idx", ObjectId::from(self.hash)).into_bytes()
    }

    fn publish(&self) -> Result<(), Error> {
        let dir = self.temp.dir;
        let idx = self.idx_name();
        let pack = sibling(&idx, b".pack");
        let mut index_lock =
            LockFile::acquire_at(dir, &idx, crate::fsx::FsyncComponent::PackMetadata)?;
        let mark_promisor = || -> Result<(), Error> {
            if !self.promisor {
                return Ok(());
            }
            let marker = sibling(&idx, b".promisor");
            if dir.lstat(&marker)?.is_none() {
                LockFile::acquire_at(dir, &marker, crate::fsx::FsyncComponent::PackMetadata)?
                    .commit_new()?;
            } else {
                dir.open_read(&marker)?;
            }
            failpoint("maintenance.pack-before-promisor-pack")?;
            Ok(())
        };
        let old = dir.lstat(&idx)?;
        let old_pack = dir.lstat(&pack)?;
        if let Some(old) = old {
            return if old_pack.is_some()
                && crate::store::pack::read_index(dir, &idx, self.hash.kind(), PACK_INDEX_LIMIT)?
                    .as_ref()
                    == Some(&self.index)
                && matches!(old.kind, Kind::File { .. })
            {
                verify_pack_checksum(dir, &pack, self.hash)?;
                mark_promisor()?;
                if let Some(mtimes) = &self.mtimes {
                    failpoint("maintenance.pack-before-mtimes")?;
                    publish_sidecar_at(dir, &sibling(&idx, b".mtimes"), mtimes)?;
                }
                if let Some(reverse) = &self.reverse {
                    failpoint("maintenance.pack-before-rev")?;
                    publish_sidecar_at(dir, &sibling(&idx, b".rev"), reverse)?;
                }
                Ok(())
            } else {
                Err(changed("existing pack index"))
            };
        }
        // Under the pack index lock, publish `.promisor` metadata before
        // installing `.pack` and `.idx` so an indexed pack never appears
        // without its promisor provenance (ADR-0003).
        mark_promisor()?;
        if old_pack.is_some() {
            verify_pack_checksum(dir, &pack, self.hash)?;
            #[cfg(unix)]
            crate::fsx::sync_file(&dir.open_read(&pack)?.0, crate::fsx::FsyncComponent::Pack)?;
        } else {
            // PackStream already hashed exactly the bytes accepted by this
            // synced inode. Move it under both locks, with no replacement
            // even if another writer races the absence check. The private
            // directory remains until the index is published or we unwind.
            let pack_lock = LockFile::acquire_at(dir, &pack, crate::fsx::FsyncComponent::Pack)?;
            check_file(dir, &pack, None)?;
            if dir.sub(&self.temp.name)?.id()? != self.temp.staging.id()? {
                return Err(changed("staged pack directory"));
            }
            // Stat data may drift between sync and rename. Accept only the
            // original regular inode, and rehash and sync it if that happens.
            let staging = &self.temp.staging;
            let current = staging
                .lstat(b"pack")?
                .ok_or_else(|| changed("staged pack"))?;
            if current != self.synced {
                if current.id != self.synced.id
                    || current.len != self.synced.len
                    || current.kind != self.synced.kind
                {
                    return Err(changed("staged pack"));
                }
                verify_pack_checksum(staging, b"pack", self.hash)?;
                #[cfg(unix)]
                crate::fsx::sync_file(
                    &staging.open_read(b"pack")?.0,
                    crate::fsx::FsyncComponent::Pack,
                )?;
                if staging.lstat(b"pack")? != Some(current) {
                    return Err(changed("staged pack"));
                }
            }
            index_lock.confirm_ownership()?;
            pack_lock.confirm_ownership()?;
            self.temp.staging.rename_to(b"pack", dir, &pack)?;
            let (_, published) = dir.open_read(&pack)?;
            if published.id != self.synced.id || published.len != self.synced.len {
                return Err(changed("published pack"));
            }
            // Windows exposes creation time in place of the inode change
            // time. Check the bytes again there before publishing an index.
            #[cfg(not(unix))]
            verify_pack_checksum(dir, &pack, self.hash)?;
            self.temp
                .staging
                .sync_component(crate::fsx::FsyncComponent::Pack)?;
        }
        dir.sync_component(crate::fsx::FsyncComponent::Pack)?;
        if let Some(mtimes) = &self.mtimes {
            failpoint("maintenance.pack-before-mtimes")?;
            publish_sidecar_at(dir, &sibling(&idx, b".mtimes"), mtimes)?;
        }
        if let Some(reverse) = &self.reverse {
            failpoint("maintenance.pack-before-rev")?;
            publish_sidecar_at(dir, &sibling(&idx, b".rev"), reverse)?;
        }
        index_lock.write_all(&self.index)?;
        index_lock.sync_content()?;
        failpoint("maintenance.pack-before-index")?;
        check_file(dir, &idx, None)?;
        index_lock.publish_synced()?;
        if self.promisor {
            failpoint("maintenance.promisor-index-published")?;
        }
        Ok(())
    }
}

fn normalize_keep_packs(keep_packs: &[Vec<u8>]) -> Result<BTreeSet<Vec<u8>>, Error> {
    let mut normalized = BTreeSet::new();
    for raw in keep_packs {
        if raw.is_empty() || raw.contains(&b'/') || raw.contains(&b'\\') {
            return Err(std::io::Error::other(format!(
                "invalid --keep-pack name '{}'",
                crate::BStr::new(raw)
            ))
            .into());
        }
        let idx = if let Some(stem) = raw.strip_suffix(b".pack") {
            [stem, b".idx"].concat()
        } else if raw.ends_with(b".idx") {
            raw.clone()
        } else {
            [raw.as_slice(), b".idx"].concat()
        };
        normalized.insert(idx);
    }
    Ok(normalized)
}

pub(super) fn resolve_repack_planner_policy(
    repo: &Repository,
) -> Result<RepackPlannerPolicy, Error> {
    let mode = match repo.config_cow("rgit.repackPlanner") {
        None => RepackPlannerMode::Auto,
        Some(bytes) => {
            let text = std::str::from_utf8(bytes.as_ref())
                .map_err(|_| Error::UnsupportedCapability("non-UTF-8 rgit.repackPlanner"))?;
            let trimmed = text.trim();
            if trimmed.eq_ignore_ascii_case("auto") {
                RepackPlannerMode::Auto
            } else if trimmed.eq_ignore_ascii_case("hierarchical") {
                RepackPlannerMode::Hierarchical
            } else if trimmed.eq_ignore_ascii_case("legacy") {
                RepackPlannerMode::Legacy
            } else {
                return Err(std::io::Error::other(format!(
                    "invalid rgit.repackPlanner value '{text}' (expected auto, hierarchical, or legacy)"
                ))
                .into());
            }
        }
    };
    let auto_bloat_min_bytes = match repo.config_cow("rgit.repackAutoBloatMinBytes") {
        None => DEFAULT_AUTO_BLOAT_MIN_BYTES,
        Some(bytes) => {
            let text = std::str::from_utf8(bytes.as_ref()).map_err(|_| {
                Error::UnsupportedCapability("non-UTF-8 rgit.repackAutoBloatMinBytes")
            })?;
            parse_pack_size_value(text)?.unwrap_or(0)
        }
    };
    Ok(RepackPlannerPolicy {
        mode,
        auto_bloat_min_bytes,
    })
}

pub(super) fn resolve_planner_config(repo: &Repository) -> Result<PlannerConfig, Error> {
    Ok(PlannerConfig {
        threads: resolve_pack_threads(repo)?,
        memory_limit_bytes: resolve_planner_memory_limit(repo)?,
        window_memory_bytes: resolve_pack_window_memory(repo)?,
        ..PlannerConfig::default()
    })
}

fn collect_commit_ref_tips(storage: &Storage<'_>) -> Vec<Oid> {
    let mut tips = BTreeSet::new();
    if let Ok(Some(head)) = storage.repo.inner.head_id() {
        tips.insert(head);
    }
    if let Ok(refs) = storage.refs() {
        for (oid, _) in refs {
            tips.insert(oid);
        }
    }
    tips.into_iter().collect()
}

fn idx_pack_hash(name: &[u8], hash: rgit_kernel::oid::HashKind) -> Option<Oid> {
    let hex = name.strip_prefix(b"pack-")?.strip_suffix(b".idx")?;
    let oid = Oid::from_hex(hex).ok()?;
    (oid.kind() == hash).then_some(oid)
}

/// Maximum cumulative un-planned loose bytes that may inherit `rgit-repack-planned`
/// when `rgit.repackAutoBloatMinBytes = 0` (ratio-only mode).
const ZERO_MIN_INHERITED_BYTE_CAP: u64 = 64 * 1024;

#[allow(clippy::too_many_arguments)]
fn update_planned_packs_after_repack(
    objects: &Anchor,
    hash: rgit_kernel::oid::HashKind,
    full_repack: bool,
    planner_policy: RepackPlannerPolicy,
    force_recompute: bool,
    is_split: bool,
    eligible_packs: &BTreeSet<Vec<u8>>,
    pack_files: &BTreeMap<Vec<u8>, Meta>,
    loose_count: usize,
    loose_bytes: u64,
    selected_count: usize,
    planned_packs: &BTreeMap<Oid, u64>,
    final_packs: &PackInventory,
    staged_main: &[StagedPack<'_>],
) {
    if !full_repack || staged_main.is_empty() {
        return;
    }
    let used_hierarchical_planner = force_recompute || is_split;
    let inherited_bytes = if used_hierarchical_planner {
        Some(0u64)
    } else if planner_policy.mode != RepackPlannerMode::Legacy
        && eligible_packs.len() == 1
        && staged_main.len() == 1
        && let Some(only_eligible) = eligible_packs.iter().next()
        && let Some(only_oid) = idx_pack_hash(only_eligible, hash)
        && let Some(&prev_inherited) = planned_packs.get(&only_oid)
        && loose_count.saturating_mul(10) <= selected_count
    {
        let eligible_bytes = pack_files
            .get(&sibling(only_eligible, b".pack"))
            .map_or(0, |m| m.len);
        let abs_cap = if planner_policy.auto_bloat_min_bytes == 0 {
            ZERO_MIN_INHERITED_BYTE_CAP
        } else {
            planner_policy.auto_bloat_min_bytes
        };
        let cumulative_cap = abs_cap.min(eligible_bytes / 10);
        let next_inherited = prev_inherited.saturating_add(loose_bytes);
        (next_inherited <= cumulative_cap).then_some(next_inherited)
    } else {
        None
    };

    if let Some(inherited) = inherited_bytes {
        let live_hashes: BTreeSet<Oid> = final_packs
            .keys()
            .filter_map(|name| idx_pack_hash(name, hash))
            .collect();
        let mut updated: BTreeMap<Oid, u64> = planned_packs
            .iter()
            .filter(|(oid, _)| live_hashes.contains(oid))
            .map(|(&oid, &bytes)| (oid, bytes))
            .collect();
        for item in staged_main {
            updated.insert(item.hash, inherited);
        }
        let _ = store_planned_packs(objects, hash, &updated);
    }
}

fn load_planned_packs(objects: &Anchor, hash: rgit_kernel::oid::HashKind) -> BTreeMap<Oid, u64> {
    let Ok(Some(info_meta)) = objects.lstat(b"info") else {
        return BTreeMap::new();
    };
    if info_meta.kind != Kind::Dir {
        return BTreeMap::new();
    }
    let Ok(info) = objects.sub(b"info") else {
        return BTreeMap::new();
    };
    let Ok(Some(meta)) = info.lstat(PLANNED_PACKS_FILE) else {
        return BTreeMap::new();
    };
    if !matches!(meta.kind, Kind::File { .. }) {
        return BTreeMap::new();
    }
    let max_len = 12 + MAX_PACKS * (32 + 8) + 32;
    let Ok(Some(raw)) = crate::store::read_optional(&info, PLANNED_PACKS_FILE, max_len) else {
        return BTreeMap::new();
    };
    decode_planned_packs(&raw, hash).unwrap_or_default()
}

fn store_planned_packs(
    objects: &Anchor,
    hash: rgit_kernel::oid::HashKind,
    packs: &BTreeMap<Oid, u64>,
) -> Result<(), Error> {
    objects.mkdir(b"info")?;
    let info = objects.sub(b"info")?;
    let bytes = encode_planned_packs(hash, packs)?;
    let mut lock = LockFile::private(
        &info,
        PLANNED_PACKS_FILE,
        crate::fsx::FsyncComponent::DerivedMetadata,
    )?;
    lock.write_all(&bytes)?;
    lock.commit_hint()
}

fn hash_tag(hash: rgit_kernel::oid::HashKind) -> u8 {
    match hash {
        rgit_kernel::oid::HashKind::Sha1 => 1,
        rgit_kernel::oid::HashKind::Sha256 => 2,
    }
}

fn encode_planned_packs(
    hash: rgit_kernel::oid::HashKind,
    packs: &BTreeMap<Oid, u64>,
) -> Result<Vec<u8>, Error> {
    let count = packs.len().min(MAX_PACKS);
    let width = hash.byte_len();
    let mut out = Vec::with_capacity(12 + count * (width + 8) + width);
    out.extend_from_slice(PLANNED_PACKS_MAGIC);
    out.push(hash_tag(hash));
    out.extend_from_slice(&[0u8; 3]);
    out.extend_from_slice(&(count as u32).to_be_bytes());
    for (oid, &inherited_bytes) in packs.iter().take(count) {
        if oid.kind() != hash {
            return Err(crate::store::Error::Malformed("planned pack hash kind").into());
        }
        out.extend_from_slice(oid.as_bytes());
        out.extend_from_slice(&inherited_bytes.to_be_bytes());
    }
    let checksum = loose::checksum(hash, out.as_slice())?;
    out.extend_from_slice(checksum.as_bytes());
    Ok(out)
}

fn decode_planned_packs(
    raw: &[u8],
    hash: rgit_kernel::oid::HashKind,
) -> Option<BTreeMap<Oid, u64>> {
    let width = hash.byte_len();
    let stride = width + 8;
    if raw.len() < 12 + width || &raw[..4] != PLANNED_PACKS_MAGIC || raw[4] != hash_tag(hash) {
        return None;
    }
    if raw[5..8] != [0u8; 3] {
        return None;
    }
    let count = u32::from_be_bytes(raw[8..12].try_into().ok()?) as usize;
    if count > MAX_PACKS {
        return None;
    }
    let body_end = 12usize.checked_add(count.checked_mul(stride)?)?;
    if raw.len() != body_end.checked_add(width)? {
        return None;
    }
    let actual = loose::checksum(hash, &raw[..body_end]).ok()?;
    if actual.as_bytes() != &raw[body_end..] {
        return None;
    }
    let mut map = BTreeMap::new();
    let mut prev: Option<Oid> = None;
    for chunk in raw[12..body_end].chunks_exact(stride) {
        let oid = Oid::from_bytes(hash, &chunk[..width]).ok()?;
        let inherited = u64::from_be_bytes(chunk[width..stride].try_into().ok()?);
        if prev.is_some_and(|p| p >= oid) {
            return None;
        }
        prev = Some(oid);
        map.insert(oid, inherited);
    }
    Some(map)
}

fn resolve_pack_threads(repo: &Repository) -> Result<usize, Error> {
    let default = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(8);
    let Some(bytes) = repo.config_cow("pack.threads") else {
        return Ok(default);
    };
    let text = std::str::from_utf8(bytes.as_ref())
        .map_err(|_| Error::UnsupportedCapability("non-UTF-8 pack.threads"))?;
    let parsed: usize = text
        .trim()
        .parse()
        .map_err(|_| std::io::Error::other(format!("invalid pack.threads value '{text}'")))?;
    if parsed == 0 {
        Ok(default)
    } else {
        Ok(parsed.clamp(1, 32))
    }
}

fn resolve_planner_memory_limit(repo: &Repository) -> Result<usize, Error> {
    let Some(bytes) = repo.config_cow("repack.plannerMemoryLimit") else {
        return Ok(DEFAULT_PLANNER_MEMORY_LIMIT);
    };
    let text = std::str::from_utf8(bytes.as_ref())
        .map_err(|_| Error::UnsupportedCapability("non-UTF-8 repack.plannerMemoryLimit"))?;
    match parse_pack_size_value(text)? {
        None => Ok(usize::MAX),
        Some(limit) => Ok(usize::try_from(limit).unwrap_or(usize::MAX)),
    }
}

fn resolve_pack_window_memory(repo: &Repository) -> Result<Option<usize>, Error> {
    let Some(bytes) = repo.config_cow("pack.windowMemory") else {
        return Ok(None);
    };
    let text = std::str::from_utf8(bytes.as_ref())
        .map_err(|_| Error::UnsupportedCapability("non-UTF-8 pack.windowMemory"))?;
    Ok(parse_pack_size_value(text)?.map(|limit| usize::try_from(limit).unwrap_or(usize::MAX)))
}

fn resolve_max_pack_size(repo: &Repository, explicit: Option<u64>) -> Result<Option<u64>, Error> {
    let raw = match explicit {
        Some(0) => None,
        Some(limit) => Some(limit),
        None => match repo.config_cow("pack.packSizeLimit") {
            Some(bytes) => {
                let text = std::str::from_utf8(bytes.as_ref())
                    .map_err(|_| Error::UnsupportedCapability("non-UTF-8 pack.packSizeLimit"))?;
                parse_pack_size_value(text)?
            }
            None => None,
        },
    };
    Ok(raw.map(|limit| limit.max(MIN_PACK_SIZE)))
}

fn parse_pack_size_value(raw: &str) -> Result<Option<u64>, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(std::io::Error::other("invalid pack size limit: empty value").into());
    }
    let (digits, shift) = match trimmed.as_bytes().last() {
        Some(b'k' | b'K') => (&trimmed[..trimmed.len() - 1], 10u32),
        Some(b'm' | b'M') => (&trimmed[..trimmed.len() - 1], 20u32),
        Some(b'g' | b'G') => (&trimmed[..trimmed.len() - 1], 30u32),
        _ => (trimmed, 0u32),
    };
    let base: u64 = digits
        .parse()
        .map_err(|_| std::io::Error::other(format!("invalid pack size limit '{raw}'")))?;
    let bytes = base
        .checked_mul(1u64 << shift)
        .ok_or_else(|| std::io::Error::other(format!("pack size limit '{raw}' overflows")))?;
    Ok((bytes > 0).then_some(bytes))
}

fn verify_pack_checksum(dir: &Anchor, path: &[u8], hash: Oid) -> Result<(), Error> {
    let (mut file, meta) = dir.open_read(path)?;
    let width = hash.kind().byte_len();
    let end = meta
        .len
        .checked_sub(width as u64)
        .ok_or_else(|| changed("pack length"))?;
    let actual = loose::checksum(hash.kind(), (&mut file).take(end))?;
    let mut trailer = [0; 32];
    file.read_exact(&mut trailer[..width])?;
    if actual != hash || &trailer[..width] != hash.as_bytes() {
        return Err(crate::store::Error::Checksum("published pack").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        maintenance::test_git as git,
        store::{bitmap::BITMAP_ROW_LOADS, hotpath_counters, reset_hotpath_counters},
    };

    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn commits(range: std::ops::Range<usize>) -> String {
        let mut stream = String::new();
        for i in range.clone() {
            stream.push_str(&format!(
                "commit refs/heads/main\ncommitter T <t@example.org> {} +0000\ndata 1\nx\n",
                1_700_000_000 + i
            ));
            if i == range.start && i != 0 {
                stream.push_str("from refs/heads/main^0\n");
            }
            for file in (0..100).filter(|file| i == 0 || *file == i % 100) {
                let body = format!("{}{file} {i}", "shared line\n".repeat(20));
                let len = body.len();
                stream.push_str(&format!(
                    "M 100644 inline wide/f{file:03}\ndata {len}\n{body}\n"
                ));
            }
        }
        stream
    }

    fn count(root: &std::path::Path, key: &str) -> Result<usize> {
        let out = git(root, &["count-objects", "-v"], "")?;
        let line = out.lines().find_map(|line| line.strip_prefix(key));
        Ok(line.ok_or("count-objects")?.trim().parse()?)
    }

    /// One packed history plus a loose tail, as each maintenance run sees it.
    #[test]
    fn bitmapped_repack_work_is_linear_in_objects() -> Result {
        let mut previous = None;
        for scale in [100, 200, 400] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            git(root, &["init", "-qb", "main"], "")?;
            git(root, &["fast-import", "--quiet"], &commits(0..scale))?;
            git(root, &["repack", "-adq"], "")?;
            let unpack = [
                "-c",
                "fastimport.unpackLimit=100000",
                "-c",
                "core.fsync=none",
            ];
            let args = [&unpack[..], &["fast-import", "--quiet"]].concat();
            git(root, &args, &commits(scale..scale + 10))?;
            let (packed, loose) = (count(root, "in-pack:")?, count(root, "count:")?);
            assert_eq!(loose, 40);

            let repo = Repository::discover(root)?;
            reset_hotpath_counters();
            BITMAP_ROW_LOADS.set(0);
            repo.repack(RepackOptions {
                all: true,
                delete: true,
                write_midx: true,
                write_bitmap: true,
                ..Default::default()
            })?;
            let work = hotpath_counters();
            let rows = BITMAP_ROW_LOADS.get();
            assert_eq!(count(root, "in-pack:")?, packed + loose);
            assert_eq!(count(root, "count:")?, 0);
            git(root, &["rev-list", "--test-bitmap", "HEAD"], "")?;
            // Existing records, deltas included, are copied. Only the loose
            // tail is compressed again, and only it was missing from the scan.
            assert_eq!(work.packed_objects, loose);
            assert!(
                rows <= loose,
                "{rows} bitmap rows for {loose} loose objects"
            );
            // One scan and one copy per packed record. Reading back a retired
            // loose object may follow a short delta chain in the new pack.
            let budget = 2 * packed + 8 * loose;
            assert!(work.pack_record_reads <= budget, "{work:?} over {budget}");
            if let Some((objects, reads)) = previous {
                assert!(work.pack_record_reads - reads <= 2 * (packed - objects) + loose);
            }
            previous = Some((packed, work.pack_record_reads));
        }
        Ok(())
    }

    #[test]
    fn planned_packs_stamp_round_trips_and_rejects_corruption() -> Result {
        for hash in [
            rgit_kernel::oid::HashKind::Sha1,
            rgit_kernel::oid::HashKind::Sha256,
        ] {
            let width = hash.byte_len();
            let oid1 =
                Oid::from_bytes(hash, &[0x11; 32][..width]).map_err(crate::store::Error::from)?;
            let oid2 =
                Oid::from_bytes(hash, &[0x22; 32][..width]).map_err(crate::store::Error::from)?;
            let map = BTreeMap::from([(oid1, 0u64), (oid2, 12_345u64)]);
            let encoded = encode_planned_packs(hash, &map)?;
            assert_eq!(decode_planned_packs(&encoded, hash), Some(map.clone()));

            // Wrong hash kind rejected.
            let other = match hash {
                rgit_kernel::oid::HashKind::Sha1 => rgit_kernel::oid::HashKind::Sha256,
                rgit_kernel::oid::HashKind::Sha256 => rgit_kernel::oid::HashKind::Sha1,
            };
            assert_eq!(decode_planned_packs(&encoded, other), None);

            // Corrupt byte rejected.
            let mut flipped = encoded.clone();
            flipped[12] ^= 0xFF;
            assert_eq!(decode_planned_packs(&flipped, hash), None);

            // Truncated rejected.
            assert_eq!(
                decode_planned_packs(&encoded[..encoded.len() - 1], hash),
                None
            );

            // Bad magic rejected.
            let mut bad_magic = encoded.clone();
            bad_magic[0] = b'X';
            assert_eq!(decode_planned_packs(&bad_magic, hash), None);
        }
        Ok(())
    }
}
