use std::{
    collections::BTreeSet,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    Error, ObjectId, Repository,
    store::{
        config,
        odb::{Object, ReadSession},
    },
    write::{
        failpoint,
        reflog_expire::{ExpireOptions, Expiry, Retention},
    },
};

use super::{
    Reachable, Storage, boxed,
    pack_plumbing::{mtime_u32, parse_cruft_expiration},
    pack_refs::pack_refs,
    repack::{
        Inputs, PackStrategy, RepackOptions, resolve_planner_config, resolve_repack_planner_policy,
    },
};

#[derive(Clone, Copy, Default)]
pub enum Prune<'a> {
    #[default]
    Configured,
    No,
    Date(&'a [u8]),
}

#[derive(Clone, Copy, Default)]
pub struct GcOptions<'a> {
    pub auto: bool,
    pub aggressive: bool,
    pub prune: Prune<'a>,
    pub keep_largest_pack: bool,
    /// Override `gc.cruftPacks` (`Some(true)` for `--cruft`, `Some(false)` for `--no-cruft`).
    pub cruft: Option<bool>,
    /// Explicit `--cruft-expiration=<approxidate>` override for cruft GC.
    pub cruft_expiration: Option<&'a str>,
}

impl Repository {
    pub fn gc(&self) -> Result<(), Error> {
        self.gc_with_options(GcOptions::default())
    }

    pub fn gc_with_options(&self, options: GcOptions<'_>) -> Result<(), Error> {
        let storage = Storage::open(self)?;
        let guard = crate::write::Advisory::acquire(&storage.objects, b"maintenance")?;
        gc(
            &storage,
            options,
            GcGuards {
                advisory: &guard,
                git: None,
            },
        )
    }
}

#[derive(Clone, Copy)]
pub(super) struct GcGuards<'a> {
    pub advisory: &'a crate::write::Advisory<'a>,
    pub git: Option<&'a crate::write::LockFile<'a>>,
}

impl GcGuards<'_> {
    pub(super) fn confirm_ownership(self) -> Result<(), Error> {
        self.advisory.confirm_ownership()?;
        if let Some(lock) = self.git {
            lock.confirm_ownership()?;
        }
        Ok(())
    }
}

pub(super) fn gc(
    storage: &Storage<'_>,
    options: GcOptions<'_>,
    guard: GcGuards<'_>,
) -> Result<(), Error> {
    let repo = storage.repo;
    storage.pack_policy(true)?;
    storage.deletion_policy(true)?;
    let _ = resolve_repack_planner_policy(repo)?;
    let _ = resolve_planner_config(repo)?;
    let shallow = storage.graph_policy()?;
    let mut packed = Reachable::default();
    let mut edges_left = super::MAX_EDGES;
    let mut observe = |id, object: &Object| packed.remember(id, object, &mut edges_left);
    let auto_input = if options.auto {
        let loose_limit = integer(repo.config_value("gc.auto"), 6700)?;
        let pack_limit = integer(repo.config_value("gc.autoPackLimit"), 50)?;
        if loose_limit <= 0 {
            return Ok(());
        }
        let input = Inputs::read_visiting(storage, &mut observe)?;
        if input.loose.len() as i64 <= loose_limit
            && (pack_limit <= 0 || input.pack_count() as i64 <= pack_limit)
        {
            return Ok(());
        }
        Some(input)
    } else {
        None
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(boxed)?;
    let now_seconds = i64::try_from(now.as_secs()).map_err(boxed)?;
    let cutoff = match options.prune {
        Prune::Configured => prune_cutoff(
            repo.config_cow("gc.pruneExpire").as_deref(),
            now_seconds,
            now.subsec_nanos(),
        )?,
        Prune::No => None,
        Prune::Date(value) => prune_cutoff(Some(value), now_seconds, now.subsec_nanos())?,
    };
    let reflogs = reflog_options(repo, now_seconds)?;
    let pack = match repo.config_value("gc.packRefs") {
        Some(b"notbare") => !repo.is_bare(),
        _ => repo.config_bool("gc.packRefs")?.unwrap_or(true),
    };
    let graph = repo.config_bool("gc.writeCommitGraph")?.unwrap_or(true);
    let bitmap = repo.config_bool("repack.writeBitmaps")?.unwrap_or(true);
    let use_cruft = match options.cruft {
        Some(flag) => flag,
        None => repo.config_bool("gc.cruftPacks")?.unwrap_or(false),
    };
    let cruft_cutoff = if use_cruft {
        if let Some(expr) = options.cruft_expiration {
            parse_cruft_expiration(expr)?
        } else {
            cutoff.map(|(seconds, _)| mtime_u32(seconds))
        }
    } else {
        None
    };
    let mut input = match auto_input {
        Some(input) => input,
        None => Inputs::read_visiting(storage, &mut observe)?,
    };
    let keep = if options.keep_largest_pack {
        input.largest_pack()
    } else {
        None
    };
    let repack = RepackOptions {
        all: true,
        delete: true,
        write_midx: true,
        write_bitmap: bitmap && storage.db.alternate_count() == 0,
        local: true,
        ..RepackOptions::default()
    };
    input.scan_keeps(storage, repack, |name| keep.as_deref() == Some(name))?;
    // A pack retired during an inventory retry may already have been visited.
    // Use only objects still present in the final inventory.
    packed.links.retain(|id, _| input.is_packed(id));
    packed.commits.retain(|id, _| packed.links.contains_key(id));
    packed
        .verified_blobs
        .retain(|id| input.is_packed(&id.oid()));
    // Check the original roots before expiring anything, including linked
    // worktrees and entries that may need to be opened from a sparse index.
    let promisor_present = if input.has_promisor_packs() {
        let closure = input.promisor_closure(storage, &shallow)?;
        for (oid, kind) in closure.absent {
            packed.links.entry(oid).or_insert((kind, Some(Vec::new())));
        }
        Some(closure.present)
    } else {
        None
    };
    let reachable = storage.closure(
        storage.roots()?,
        &shallow,
        graph && shallow.is_empty(),
        packed,
    )?;

    // Match C Git's gc repack behavior when an existing commit-graph (single or
    // split chain) still names a pruned unreachable parent reachable from an
    // unexpired unreachable commit.
    // Cruft expiration expires `mtime_u32(sec) <= cruft_cutoff` (keeping only
    // strictly later seconds), so compare against `(cruft_cutoff + 1, 0)`.
    let stale_cutoff = if use_cruft {
        cruft_cutoff.map(|seconds| (i64::from(seconds) + 1, 0))
    } else {
        cutoff
    };
    if let Some(active_cutoff) = stale_cutoff {
        check_stale_commit_graph(storage, &input, &reachable, &shallow, active_cutoff)?;
    }

    failpoint("maintenance.gc-before-repack")?;
    guard.confirm_ownership()?;
    if use_cruft {
        let kept_ids = input.kept_pack_ids();
        let mut reachable_selected: BTreeSet<_> = reachable
            .links
            .keys()
            .filter(|id| {
                (input.is_packed(id) || input.loose.contains_key(id)) && !kept_ids.contains(id)
            })
            .copied()
            .collect();
        input.exclude_pack(&mut reachable_selected, keep.as_deref());
        input.run_cruft(
            storage,
            repack,
            &reachable_selected,
            cruft_cutoff,
            PackStrategy {
                gc: Some(guard),
                keep: keep.as_deref(),
                aggressive: options.aggressive,
                known_links: Some(crate::store::bitmap::Known::Reachable(&reachable.links)),
                promisor_present: promisor_present.as_ref(),
                ..PackStrategy::default()
            },
            true,
        )?;
    } else {
        let expired: BTreeSet<_> = input
            .loose
            .iter()
            .filter_map(|(&id, meta)| cutoff.filter(|&cutoff| meta.mtime < cutoff).map(|_| id))
            .collect();
        let mut selected = input.non_cruft_packed_ids();
        // Like C Git's gc, keep objects that only an alternate holds external.
        selected.extend(
            reachable
                .links
                .keys()
                .filter(|id| input.is_packed(id) || input.loose.contains_key(id))
                .copied(),
        );
        // Preserve reachability if a concurrent writer names an expired object
        // after the snapshot. Every removed loose name has a durable packed copy.
        selected.extend(expired.iter().copied());
        input.exclude_pack(&mut selected, keep.as_deref());
        let kept_ids = input.kept_pack_ids();
        if !kept_ids.is_empty() {
            selected.retain(|id| !kept_ids.contains(id));
        }
        input.run(
            storage,
            repack,
            &selected,
            PackStrategy {
                gc: Some(guard),
                keep: keep.as_deref(),
                aggressive: options.aggressive,
                known_links: Some(crate::store::bitmap::Known::Reachable(&reachable.links)),
                promisor_present: promisor_present.as_ref(),
                ..PackStrategy::default()
            },
            |id| reachable.links.contains_key(&id) || expired.contains(&id),
        )?;
    }
    failpoint("maintenance.gc-after-repack")?;
    guard.confirm_ownership()?;
    if let Some(cutoff) = cutoff {
        prune_pack_temps(storage, guard, cutoff)?;
    }
    guard.confirm_ownership()?;
    repo.expire_maintenance_reflogs(&reflogs)?;
    if pack {
        guard.confirm_ownership()?;
        pack_refs(storage)?;
    }
    if graph {
        guard.confirm_ownership()?;
        if promisor_present.is_some() {
            write_promisor_commit_graph(storage, &shallow, reachable.commits)?;
        } else {
            super::commit_graph::write(storage, reachable.commits, &Default::default())?;
        }
    }
    Ok(())
}

/// Write a single commit-graph covering all locally present reachable commits
/// in a repository with `.promisor` packs, without triggering any lazy fetch.
fn write_promisor_commit_graph(
    storage: &Storage<'_>,
    shallow: &BTreeSet<rgit_kernel::oid::Oid>,
    mut cached: super::commit_graph::CommitCache,
) -> Result<(), Error> {
    if !shallow.is_empty() || !crate::replace::for_reads(&storage.repo.inner)?.is_empty() {
        return Ok(());
    }
    let v2 = match storage.repo.config_value("commitGraph.generationVersion") {
        None | Some(b"2") => true,
        Some(b"1") => false,
        Some(_) => {
            return Err(Error::UnsupportedCapability(
                "commitGraph.generationVersion other than 1 or 2",
            ));
        }
    };
    let single = crate::store::read_optional(
        &storage.objects,
        crate::store::commit_graph::GRAPH,
        crate::store::commit_graph::MAX_FILE,
    )?;
    if crate::store::read_optional(
        &storage.objects,
        crate::store::commit_graph::CHAIN,
        128 * crate::store::commit_graph::MAX_LAYERS,
    )?
    .is_some()
    {
        return Ok(());
    }
    let mut read = ReadSession::new(&storage.db);
    read.long_walk = true;
    let mut pending = Vec::new();
    for (tip, expected) in storage.refs()? {
        let (id, object) = match read.peel(tip, None) {
            Ok(peeled) => peeled,
            Err(crate::store::Error::MissingObject(_)) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        super::expect_kind(expected, object.kind)?;
        if object.kind == rgit_kernel::oid::ObjectKind::Commit {
            cached
                .entry(id)
                .or_insert_with(|| super::commit_graph::decode_commit(id, &object));
            pending.push(id);
        }
    }
    let mut commits = std::collections::BTreeMap::new();
    while let Some(id) = pending.pop() {
        if commits.contains_key(&id) {
            continue;
        }
        let commit = match cached.remove(&id) {
            Some(result) => result?,
            None => match read.read(id) {
                Ok(object) => {
                    if object.kind != rgit_kernel::oid::ObjectKind::Commit {
                        return Err(Error::UnexpectedKind {
                            expected: crate::ObjectKind::Commit,
                            actual: object.kind.into(),
                        });
                    }
                    super::commit_graph::decode_commit(id, &object)?
                }
                Err(crate::store::Error::MissingObject(_)) => return Ok(()),
                Err(error) => return Err(error.into()),
            },
        };
        for &parent in &commit.parents {
            if !commits.contains_key(&parent) {
                pending.push(parent);
            }
        }
        commits.insert(id, commit);
        if commits.len() > super::MAX_OBJECTS {
            return Err(crate::store::Error::Limit("commit-graph size").into());
        }
    }
    if commits.is_empty() {
        return Ok(());
    }
    let commits: Vec<_> = commits.into_values().collect();
    let bytes = crate::store::commit_graph::Graph::default().encode_layer(
        storage.hash,
        &commits,
        v2,
        None,
    )?;
    storage.objects.mkdir(b"info")?;
    storage
        .objects
        .sync_component(crate::fsx::FsyncComponent::CommitGraph)?;
    super::publish(
        &storage.objects,
        crate::store::commit_graph::GRAPH,
        single.as_deref(),
        &bytes,
        "maintenance.graph-before-publish",
    )
}

/// Detect stale commit-graph entries referenced by unexpired unreachable
/// commits, matching C Git's `fatal: unable to read <oid>` failure so callers
/// (such as stale commit-graph recovery paths) can detect and rebuild the graph.
fn check_stale_commit_graph(
    storage: &Storage<'_>,
    input: &Inputs<'_>,
    reachable: &Reachable,
    shallow: &BTreeSet<rgit_kernel::oid::Oid>,
    cutoff: (i64, u32),
) -> Result<(), Error> {
    if !shallow.is_empty()
        || storage.repo.config_bool("core.commitGraph")? == Some(false)
        || !crate::replace::for_reads(&storage.repo.inner)?.is_empty()
    {
        return Ok(());
    }
    let Ok(Some((graph, _))) = crate::store::commit_graph::load(&storage.objects, storage.hash)
    else {
        return Ok(());
    };
    if graph.commits.is_empty() {
        return Ok(());
    }

    let mut visited = vec![false; graph.commits.len()];
    let mut stack = Vec::new();

    for (&id, meta) in &input.loose {
        if reachable.links.contains_key(&id) || meta.mtime < cutoff {
            continue;
        }
        if let Some(row) = graph.position(id) {
            if !visited[row] {
                visited[row] = true;
                stack.push(row);
            }
        } else if let Some((rgit_kernel::oid::ObjectKind::Commit, _)) =
            storage.db.loose_header(id)?
            && let Some(object) = crate::store::loose::read(&storage.objects, id)?
            && let Ok(parents) = crate::graph::commit_parents(&object.data, storage.hash)
        {
            for parent in parents {
                if let Some(row) = graph.position(parent.oid())
                    && !visited[row]
                {
                    visited[row] = true;
                    stack.push(row);
                }
            }
        }
    }

    for id in input.unexpired_packed_ids(cutoff) {
        if reachable.links.contains_key(&id) {
            continue;
        }
        if let Some(row) = graph.position(id)
            && !visited[row]
        {
            visited[row] = true;
            stack.push(row);
        }
    }

    let mut reader = None;
    while let Some(row) = stack.pop() {
        let id = graph.commits[row].id;
        if reachable.links.contains_key(&id) {
            continue;
        }
        let present = if input.is_packed(&id) || input.loose.contains_key(&id) {
            true
        } else {
            match reader
                .get_or_insert_with(|| ReadSession::new(&storage.db))
                .read_header(id)
            {
                Ok(_) => true,
                Err(crate::store::Error::MissingObject(_)) => false,
                Err(error) => return Err(error.into()),
            }
        };
        if !present {
            return Err(
                std::io::Error::other(format!("unable to read {}", ObjectId::from(id))).into(),
            );
        }
        for &parent in &graph.parents[row] {
            let parent = parent as usize;
            if !visited[parent] {
                visited[parent] = true;
                stack.push(parent);
            }
        }
    }
    Ok(())
}

pub(super) fn integer(value: Option<&[u8]>, default: i64) -> Result<i64, Error> {
    value.map_or(Ok(default), |bytes| {
        std::str::from_utf8(bytes)
            .map_err(boxed)?
            .trim()
            .parse()
            .map_err(boxed)
    })
}

pub(super) fn prune_cutoff(
    value: Option<&[u8]>,
    now: i64,
    nanos: u32,
) -> Result<Option<(i64, u32)>, Error> {
    let date = value.map_or(Ok("2.weeks.ago"), |bytes| {
        std::str::from_utf8(bytes).map_err(boxed)
    })?;
    let expiry = Expiry::parse(date, now)?;
    Ok(match expiry {
        Expiry::Never => None,
        Expiry::All => Some((i64::MAX, u32::MAX)),
        Expiry::Before(seconds) => Some((
            seconds,
            if date.eq_ignore_ascii_case("now") {
                nanos
            } else {
                0
            },
        )),
    })
}

fn reflog_options(repo: &Repository, now: i64) -> Result<ExpireOptions, Error> {
    let mut options = ExpireOptions {
        now,
        all: true,
        ..ExpireOptions::default()
    };
    // The first matching pattern wins. Repeated settings update that
    // pattern's values without changing its position in the config stream.
    let mut positions = std::collections::BTreeMap::new();
    let overrides = crate::config_overrides();
    for entry in std::iter::once(repo.inner.config())
        .chain(repo.inner.worktree_config())
        .chain(overrides.as_deref())
        .flat_map(config::Config::entries)
    {
        if entry.section.as_ref() != b"gc" {
            continue;
        }
        let unreachable = match entry.name.as_slice() {
            b"reflogexpire" => false,
            b"reflogexpireunreachable" => true,
            _ => continue,
        };
        let value = entry
            .value
            .as_deref()
            .ok_or(Error::UnsupportedCapability("missing reflog expiry value"))?;
        let expiry = Expiry::parse(std::str::from_utf8(value).map_err(boxed)?, now)?;
        let retention = match &entry.subsection {
            Some(name) => {
                let position = positions.entry(name).or_insert_with(|| {
                    options.scoped.push((name.to_vec(), Retention::default()));
                    options.scoped.len() - 1
                });
                &mut options.scoped[*position].1
            }
            None => &mut options.configured,
        };
        if unreachable {
            retention.unreachable = Some(expiry);
        } else {
            retention.expire = Some(expiry);
        }
    }
    Ok(options)
}

/// Git's unindexed temporary pack and index basenames have no role in
/// publication. Never treat arbitrary sidecars or lockfiles as temporaries.
fn prune_pack_temps(
    storage: &Storage<'_>,
    guard: GcGuards<'_>,
    cutoff: (i64, u32),
) -> Result<(), Error> {
    use crate::fsx::{FsyncComponent, Kind};
    if storage.objects.lstat(b"pack")?.is_none() {
        return Ok(());
    }
    let pack = storage.objects.sub(b"pack")?;
    for (name, kind) in storage.objects.read_dir(b"pack")? {
        if !matches!(kind, Kind::File { .. }) || !rgit_kernel::pack_keep::temporary(&name) {
            continue;
        }
        let Some(meta) = pack.lstat(&name)? else {
            continue;
        };
        if !matches!(meta.kind, Kind::File { .. }) || meta.mtime >= cutoff {
            continue;
        }
        failpoint("maintenance.before-temp-unlink")?;
        guard.confirm_ownership()?;
        storage.confirm_pack_dir(&pack)?;
        if pack.lstat(&[name.as_slice(), b".idx"].concat())?.is_none()
            && pack.lstat(&name)? == Some(meta)
        {
            super::prune::unlink_in(&pack, b"pack", &name)?;
            super::prune::sync_dir(&pack, b"pack", FsyncComponent::Pack)?;
        }
    }
    Ok(())
}
