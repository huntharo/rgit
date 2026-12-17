use std::{
    collections::BTreeSet,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    Error, Repository,
    store::{config, odb::Object},
    write::{
        failpoint,
        reflog_expire::{ExpireOptions, Expiry, Retention},
    },
};

use super::{
    Reachable, Storage, boxed,
    pack_plumbing::{mtime_u32, parse_cruft_expiration},
    pack_refs::pack_refs,
    repack::{Inputs, PackStrategy, RepackOptions},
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
    storage.mutation_policy()?;
    storage.deletion_policy(true)?;
    let shallow = storage.graph_policy()?;
    let mut packed = Reachable::default();
    let mut edges_left = 65_536;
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
            repo.config_value("gc.pruneExpire"),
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
    let input = match auto_input {
        Some(input) => input,
        None => Inputs::read_visiting(storage, &mut observe)?,
    };
    // A pack retired during an inventory retry may already have been visited.
    // Use only objects still present in the final inventory.
    packed.links.retain(|id, _| input.packed_ids.contains(id));
    packed.commits.retain(|id, _| packed.links.contains_key(id));
    // Check the original roots before expiring anything, including linked
    // worktrees and entries that may need to be opened from a sparse index.
    let reachable = storage.closure(
        storage.roots()?,
        &shallow,
        graph && shallow.is_empty(),
        packed,
    )?;

    failpoint("maintenance.gc-before-repack")?;
    guard.confirm_ownership()?;
    if use_cruft {
        let mut reachable_selected: BTreeSet<_> = reachable
            .links
            .keys()
            .filter(|id| input.packed_ids.contains(id) || input.loose.contains_key(id))
            .copied()
            .collect();
        let keep = if options.keep_largest_pack {
            input.largest_pack().map(|(name, rows)| {
                reachable_selected.retain(|id| !rows.contains_key(id));
                name
            })
        } else {
            None
        };
        input.run_cruft(
            storage,
            RepackOptions {
                all: true,
                delete: true,
                write_midx: true,
                write_bitmap: bitmap && storage.db.alternate_count() == 0,
                local: true,
                write_rev_index: None,
            },
            &reachable_selected,
            cruft_cutoff,
            PackStrategy {
                gc: Some(guard),
                keep: keep.as_deref(),
                aggressive: options.aggressive,
                known_links: Some(crate::store::bitmap::Known::Reachable(&reachable.links)),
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
                .filter(|id| input.packed_ids.contains(id) || input.loose.contains_key(id))
                .copied(),
        );
        // Preserve reachability if a concurrent writer names an expired object
        // after the snapshot. Every removed loose name has a durable packed copy.
        selected.extend(expired.iter().copied());
        let keep = if options.keep_largest_pack {
            input.largest_pack().map(|(name, rows)| {
                selected.retain(|id| !rows.contains_key(id));
                name
            })
        } else {
            None
        };
        input.run(
            storage,
            RepackOptions {
                all: true,
                delete: true,
                write_midx: true,
                write_bitmap: bitmap && storage.db.alternate_count() == 0,
                local: true,
                write_rev_index: None,
            },
            &selected,
            PackStrategy {
                gc: Some(guard),
                keep: keep.as_deref(),
                aggressive: options.aggressive,
                known_links: Some(crate::store::bitmap::Known::Reachable(&reachable.links)),
                ..PackStrategy::default()
            },
            |id| reachable.links.contains_key(&id) || expired.contains(&id),
        )?;
    }
    failpoint("maintenance.gc-after-repack")?;
    guard.confirm_ownership()?;
    repo.expire_maintenance_reflogs(&reflogs)?;
    if pack {
        guard.confirm_ownership()?;
        pack_refs(storage)?;
    }
    if graph {
        guard.confirm_ownership()?;
        super::commit_graph::write(storage, reachable.commits, &Default::default())?;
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

fn prune_cutoff(value: Option<&[u8]>, now: i64, nanos: u32) -> Result<Option<(i64, u32)>, Error> {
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
    let mut scoped = std::collections::BTreeMap::<Vec<u8>, Retention>::new();
    for entry in std::iter::once(repo.inner.config())
        .chain(repo.inner.worktree_config())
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
            Some(name) => scoped.entry(name.to_vec()).or_default(),
            None => &mut options.configured,
        };
        if unreachable {
            retention.unreachable = Some(expiry);
        } else {
            retention.expire = Some(expiry);
        }
    }
    options.scoped = scoped.into_iter().collect();
    Ok(options)
}
