use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use rgit_kernel::{oid::HashKind, refname::validate_refname};

use crate::{
    ObjectId, Repository,
    fsx::{Anchor, Root},
    write::{
        self, InitOptions, LocalRepository, LockFile, ObjectFormat, RefAction, RefEdit,
        RefExpectation, RefFormat, ResetMode,
    },
};

use super::{
    Error, Options, RemoteRef, RemoteRefs, approve, bundle_uri,
    local::{FetchRequest, Peer},
    promisor::{self, Filter},
    quarantine::{IncomingFsck, PrivateDir, Quarantine, Validation, preflight},
    shallow::{self, Depth},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagDifference {
    pub name: Vec<u8>,
    pub local: Option<ObjectId>,
    pub remote: Option<ObjectId>,
}

#[derive(Debug)]
pub enum FetchChangeKind {
    Created,
    Pruned,
    FastForward,
    Forced,
    TagUpdate,
}

#[derive(Debug)]
pub struct FetchChange {
    pub name: Vec<u8>,
    pub old: ObjectId,
    pub new: ObjectId,
    pub kind: FetchChangeKind,
}

#[derive(Debug)]
pub struct FetchOutcome {
    pub changes: Vec<FetchChange>,
    pub updated: Vec<Vec<u8>>,
    pub tags: Vec<TagDifference>,
    /// Records written to `FETCH_HEAD`, merge candidates first.
    pub fetch_head: Vec<FetchHeadEntry>,
}

/// One `FETCH_HEAD` record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchHeadEntry {
    pub id: ObjectId,
    /// The advertised remote reference name (`HEAD` for a bare URL fetch).
    pub name: Vec<u8>,
    pub for_merge: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FetchOptions<'a> {
    pub refspecs: &'a [&'a [u8]],
    pub force: bool,
    pub filter: Option<&'a [u8]>,
    pub prune: bool,
    pub tags: bool,
    /// Suppress automatic tag following for this fetch.
    pub no_tags: bool,
    pub depth: Option<NonZeroU32>,
    pub deepen: Option<NonZeroU32>,
    pub cut: shallow::ShallowCut<'a>,
    pub unshallow: bool,
    pub update_shallow: bool,
    /// Leave `FETCH_HEAD` unchanged (`--no-write-fetch-head`).
    pub no_write_fetch_head: bool,
    /// Append under the FETCH_HEAD lock, including later group members.
    pub append: bool,
    /// Validate the transfer but leave packs, refs and FETCH_HEAD unpublished.
    pub dry_run: bool,
}

pub fn fetch(
    repo: &super::TransportRepository,
    remote: &[u8],
    options: &Options,
) -> Result<FetchOutcome, Error> {
    fetch_with(repo, remote, FetchOptions::default(), options)
}

pub fn fetch_with(
    repo: &super::TransportRepository,
    remote: &[u8],
    fetch: FetchOptions<'_>,
    options: &Options,
) -> Result<FetchOutcome, Error> {
    let _fsync = repo.0.enter_fsync_policy()?;
    let children = if fetch.dry_run {
        Vec::new()
    } else {
        fetch_children(&repo.0, options)?
    };
    let (outcome, _) =
        fetch_with_heads(&repo.0, remote, fetch, options, FetchDestination::Tracking)?;
    fetch_populated(children, fetch.no_write_fetch_head)?;
    Ok(outcome)
}

// Resolve child remotes and enforce protected protocol policy before
// publishing any tracking updates. Never reuse a parent hook or service.
fn fetch_children(
    repo: &Repository,
    options: &Options,
) -> Result<Vec<(Repository, Options)>, Error> {
    fn visit(
        repo: &Repository,
        options: &Options,
        children: &mut Vec<(Repository, Options)>,
        depth: usize,
    ) -> Result<(), Error> {
        if depth > 64 {
            return Err(Error::Protocol("submodule recursion limit"));
        }
        for module in repo.submodule_populated()? {
            let child = module.repo;
            let transport = options.for_module(module.worktree);
            let endpoint = approve(
                Some(&child),
                child.default_module_remote()?,
                super::SshService::Upload,
                &transport,
            )?;
            if endpoint.named.is_none() {
                return Err(Error::Protocol("submodule remote is missing"));
            }
            super::submodule_protocol(&child, &endpoint.url, &transport)?;
            visit(&child, options, children, depth + 1)?;
            children.push((child, transport));
        }
        Ok(())
    }
    let mut children = Vec::new();
    if options.recurse_submodules {
        visit(repo, options, &mut children, 0)?;
    }
    Ok(children)
}

fn fetch_populated(
    children: Vec<(Repository, Options)>,
    no_write_fetch_head: bool,
) -> Result<(), Error> {
    for (child, options) in children {
        fetch_with_heads(
            &child,
            child.default_module_remote()?,
            FetchOptions {
                no_write_fetch_head,
                ..Default::default()
            },
            &options,
            FetchDestination::Tracking,
        )?;
    }
    Ok(())
}

pub fn prune(
    repo: &super::TransportRepository,
    remote: &[u8],
    options: &Options,
) -> Result<Vec<Vec<u8>>, Error> {
    prune_with_preview(repo, remote, options, false)
}

pub fn prune_with_preview(
    repo: &super::TransportRepository,
    remote: &[u8],
    options: &Options,
    dry_run: bool,
) -> Result<Vec<Vec<u8>>, Error> {
    let super::Approved {
        url,
        executable,
        named,
    } = approve(Some(&repo.0), remote, super::SshService::Upload, options)?;
    let name = named.ok_or(Error::Protocol("prune requires a configured remote"))?;
    let specs = tracking_specs(&repo.0, &name)?;
    let announced = Peer::open(&url, executable, options, Some(&repo.0))?.list()?;
    if announced.object_format != repo.0.object_hash() {
        return Err(Error::Protocol(
            "remote object format differs from local repository",
        ));
    }
    let mut edits = BTreeMap::new();
    plan_prune(&local_refs(&repo.0)?, &announced, &specs, &mut edits, false);
    let edits: Vec<_> = edits.into_values().collect();
    if !dry_run {
        repo.0
            .publish_transport_refs(&edits, false, || options.cancellation.check())?;
    }
    Ok(edits.into_iter().map(|edit| edit.name).collect())
}

pub fn remote_names(repo: &super::TransportRepository) -> Vec<Vec<u8>> {
    super::configuration(&repo.0)
        .filter(|entry| entry.section.as_ref() == b"remote" && entry.name == b"url")
        .filter_map(|entry| entry.subsection.as_deref().map(<[u8]>::to_vec))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

enum FetchDestination<'a> {
    Tracking,
    /// Pull: the remote branch to integrate and whether it was named explicitly.
    Integrate(&'a [u8], bool),
    Prefetch,
}

pub(crate) fn prefetch(repo: &Repository, options: &Options) -> Result<(), Error> {
    let remotes = super::configuration(repo)
        .filter(|entry| entry.section.as_ref() == b"remote" && entry.name == b"url")
        .filter_map(|entry| entry.subsection.as_deref())
        .collect::<BTreeSet<_>>();
    for name in remotes {
        let skip = super::configuration(repo)
            .filter(|entry| {
                entry.section.as_ref() == b"remote"
                    && entry.subsection.as_deref() == Some(name)
                    && matches!(
                        entry.name.as_slice(),
                        b"skipfetchall" | b"skipdefaultupdate"
                    )
            })
            .last()
            .map(crate::store::config::boolean)
            .transpose()?;
        if skip == Some(true) {
            continue;
        }
        fetch_with_heads(
            repo,
            name,
            FetchOptions {
                prune: true,
                ..FetchOptions::default()
            },
            options,
            FetchDestination::Prefetch,
        )?;
    }
    Ok(())
}

fn prefetch_ref(name: &[u8]) -> Vec<u8> {
    [
        b"refs/prefetch/".as_slice(),
        name.strip_prefix(b"refs/").unwrap_or(name),
    ]
    .concat()
}

/// Resolve incoming object fsck settings (`fetch.fsckObjects`,
/// `transfer.fsckObjects`, and `fetch.fsck.<msg-id>`) from the active config
/// stack before any write or pack publication.
pub(super) fn resolve_incoming_fsck(
    repo: Option<&Repository>,
    options: &Options,
) -> Result<Option<IncomingFsck>, Error> {
    let stack = super::config_stack(repo, options)?;
    match &stack {
        Some(stack) => IncomingFsck::resolve(stack.iter().map(|setting| &setting.entry)),
        None => IncomingFsck::resolve(repo.into_iter().flat_map(super::configuration)),
    }
}

fn fetch_with_heads(
    repo: &Repository,
    remote: &[u8],
    fetch: FetchOptions<'_>,
    options: &Options,
    destination: FetchDestination<'_>,
) -> Result<(FetchOutcome, Option<ObjectId>), Error> {
    let (branch, explicit) = match destination {
        FetchDestination::Integrate(branch, explicit) => (Some(branch), explicit),
        FetchDestination::Tracking | FetchDestination::Prefetch => (None, false),
    };
    let prefetch = matches!(destination, FetchDestination::Prefetch);
    let fsck = resolve_incoming_fsck(Some(repo), options)?;
    let super::Approved {
        url,
        executable,
        named: remote_name,
    } = approve(Some(repo), remote, super::SshService::Upload, options)?;
    let filter = match (fetch.filter, remote_name.as_deref()) {
        (Some(filter), Some(_)) => Some(Filter::parse(filter)?),
        (Some(filter), None) => {
            Filter::parse(filter)?;
            return Err(Error::Protocol(
                "filtered fetch requires a configured remote",
            ));
        }
        (None, Some(name)) => promisor::remote_filter(repo, name)?,
        (None, None) => None,
    };
    let upstream_head = if options.set_upstream && !fetch.dry_run && !prefetch {
        repo.inner.head_reference()?.0
    } else {
        None
    };
    let mut fetch = fetch;
    let stack = super::config_stack(Some(repo), options)?;
    let algorithm = match &stack {
        Some(stack) => stack
            .iter()
            .rev()
            .map(|s| &s.entry)
            .find(|e| {
                e.section.as_ref() == b"fetch"
                    && e.subsection.is_none()
                    && e.name == b"negotiationalgorithm"
            })
            .and_then(|e| e.value.as_deref()),
        None => repo.config_value("fetch.negotiationalgorithm"),
    };
    let noop = algorithm.is_some_and(|value| value.eq_ignore_ascii_case(b"noop"));
    let skipping = algorithm.is_some_and(|value| value.eq_ignore_ascii_case(b"skipping"));
    if !fetch.tags
        && !fetch.no_tags
        && !prefetch
        && let Some(name) = remote_name.as_deref()
    {
        let entries: Box<dyn Iterator<Item = &crate::store::config::Entry> + '_> = match &stack {
            Some(stack) => Box::new(stack.iter().map(|s| &s.entry)),
            None => Box::new(super::configuration(repo)),
        };
        match entries
            .filter(|e| {
                e.section.as_ref() == b"remote"
                    && e.subsection.as_deref() == Some(name)
                    && e.name == b"tagopt"
            })
            .last()
            .and_then(|e| e.value.as_deref())
        {
            Some(b"--no-tags") => fetch.no_tags = true,
            Some(b"--tags") => fetch.tags = true,
            _ => {}
        }
    }
    let root = preflight(repo)?;
    let local: BTreeMap<Vec<u8>, ObjectId> = repo
        .inner
        .reference_names_and_ids()?
        .into_iter()
        .map(|r| (r.name, r.oid.into()))
        .collect();
    let specs = remote_name
        .as_deref()
        .filter(|_| !options.explicit_tracking_only)
        .map(|name| tracking_specs(repo, name))
        .transpose()?
        .unwrap_or_default();
    let depth = depth_request(fetch.depth, fetch.deepen, fetch.cut, fetch.unshallow)?;
    let requested = fetch
        .refspecs
        .iter()
        .map(|raw| FetchSpec::parse(raw, repo.object_hash()))
        .collect::<Result<Vec<_>, _>>()?;
    if options.explicit_tracking_only && requested.is_empty() {
        return Err(Error::Protocol("empty refmap requires explicit refspecs"));
    }
    if options.atomic_fetch {
        let [spec] = requested.as_slice() else {
            return Err(Error::Protocol("atomic fetch requires a single refspec"));
        };
        if !options.explicit_tracking_only
            || !fetch.no_tags
            || !fetch.no_write_fetch_head
            || fetch.prune
            || spec.source.contains(&b'*')
            || !spec
                .target
                .is_some_and(|name| name.starts_with(b"refs/remotes/"))
        {
            return Err(Error::Protocol(
                "atomic fetch requires a single tracking destination, --refmap=, --no-tags and --no-write-fetch-head",
            ));
        }
    }
    let mut peer = Peer::open(&url, executable, options, Some(repo))?;
    let local_peer = matches!(peer, Peer::Local(..));
    let mut announced = match &peer {
        Peer::Local(source, cancel) => {
            super::local::list_with_peels(source, cancel, super::local::Peels::PackedHints)?
        }
        _ => peer.list_for_fetch(filter.is_some())?,
    };
    if local_peer && let Peer::Local(source, cancel) = &peer {
        let mut source_peeler: Option<
            crate::store::odb::ReadSession<crate::store::odb::ObjectDatabase>,
        > = None;
        let mut source_lookups = 0usize;
        let follow_tags_preview = !fetch.no_tags
            && (if requested.is_empty() {
                !specs.is_empty()
            } else {
                requested.iter().any(|spec| spec.target.is_some())
            });
        for reference in &mut announced.refs {
            let Some(new) = reference.id else { continue };
            if !reference.name.starts_with(b"refs/tags/") {
                continue;
            }
            let selected_by_req = requested.iter().any(|spec| {
                !spec.negative
                    && (spec.capture(&reference.name).is_some()
                        || (options.explicit_tracking_only
                            && spec.source.len() == repo.object_hash().byte_len() * 2
                            && spec.source.iter().all(u8::is_ascii_hexdigit)
                            && spec.source.eq_ignore_ascii_case(new.to_string().as_bytes())))
            });
            let selected_by_spec = !explicit
                && requested.is_empty()
                && specs
                    .iter()
                    .any(|spec| spec.destination(&reference.name).is_some());
            let candidate_follow = !prefetch
                && follow_tags_preview
                && !selected_by_req
                && !local.contains_key(&reference.name);
            if selected_by_req || selected_by_spec || fetch.tags || candidate_follow {
                cancel.check()?;
                let session = match &mut source_peeler {
                    Some(session) => session,
                    None => source_peeler.insert(crate::store::odb::ReadSession::new(
                        source.inner.local_object_database()?,
                    )),
                };
                source_lookups += 1;
                if source_lookups == 1024 {
                    session.expect_long_walk();
                }
                super::fetch_pack::bump_tag_peels();
                let (id, _) = session.peel(new.oid(), None)?;
                reference.peeled = (id != new.oid()).then(|| id.into());
            } else {
                reference.peeled = None;
            }
        }
    }
    if peer.legacy()
        && (depth != Depth::Keep || !shallow::read(repo, repo.inner.shared())?.is_empty())
    {
        return Err(Error::Protocol("shallow fetch requires Git protocol v2"));
    }
    let mut prior_tips = BTreeSet::new();
    let mut unchanged = BTreeMap::new();
    let mut sources = Vec::new();
    let mut refs = Vec::new();
    let mut optional_tags = Vec::new();
    let mut updates = BTreeMap::new();
    if announced.object_format != repo.object_hash() {
        return Err(Error::Protocol(
            "remote object format differs from local repository",
        ));
    }
    let mut integration_target = None;
    let mut listed = Vec::new();
    let mut found = vec![false; requested.len()];
    let mut selected = BTreeMap::new();
    let mut destinations = BTreeSet::new();
    let mut rejected_tag = false;
    let mut require_ff = BTreeSet::new();
    let mut merge = if !prefetch && requested.is_empty() {
        merge_candidates(repo, remote_name.as_deref(), branch)?
    } else {
        BTreeSet::new()
    };
    if !prefetch && requested.is_empty() && merge.is_empty() {
        // Without a configured upstream, the first literal mapping is
        // mergeable. A wildcard does not pick an arbitrary branch.
        if specs.is_empty() {
            merge.insert(b"HEAD".to_vec());
        } else if let Some(source) = specs[0].literal_source() {
            merge.insert(source.to_vec());
        }
    }
    // Configured exclusions also constrain branch.merge outside the
    // positive mappings. Every mapping shares the same exclusion list.
    if branch.is_none()
        && let Some(spec) = specs.first()
    {
        merge.retain(|name| !spec.excludes(name));
    }
    let follow_tags = !fetch.no_tags
        && (if requested.is_empty() {
            !specs.is_empty()
        } else {
            requested.iter().any(|spec| spec.target.is_some())
        });
    let tag_db = follow_tags
        .then(|| repo.inner.local_object_database())
        .transpose()?;
    let mut tag_reader = tag_db.as_ref().map(crate::store::odb::ReadSession::new);
    for reference in &announced.refs {
        let Some(new) = reference.id else { continue };
        let mut fetch_ref = false;
        let mut targets = BTreeMap::new();
        let mut chosen = false;
        let mut pinned = false;
        for (i, spec) in requested.iter().enumerate() {
            if spec.negative {
                continue;
            }
            if options.explicit_tracking_only
                && spec.source.len() == repo.object_hash().byte_len() * 2
                && spec.source.iter().all(u8::is_ascii_hexdigit)
            {
                // A pinned object selects one advertised tip and only its
                // explicit destination, even if HEAD advertises it too.
                if !found[i] && spec.source.eq_ignore_ascii_case(new.to_string().as_bytes()) {
                    found[i] = true;
                    chosen = true;
                    pinned = true;
                    selected.entry(reference.name.clone()).or_insert(i);
                    if let Some(target) = spec.target {
                        targets.insert(target.to_vec(), spec.force || fetch.force);
                    }
                }
                continue;
            }
            if let Some(capture) = spec.capture(&reference.name) {
                found[i] = true;
                chosen = true;
                selected.entry(reference.name.clone()).or_insert(i);
                if let Some(target) = spec.target {
                    targets.insert(substitute(target, capture), spec.force || fetch.force);
                }
            }
        }
        if requested
            .iter()
            .any(|spec| spec.negative && spec.capture(&reference.name).is_some())
        {
            continue;
        }
        if chosen {
            if targets.is_empty() {
                sources.push(reference);
            }
            fetch_ref = true;
            listed.push(reference);
        }
        if !requested.is_empty() && !chosen && !reference.name.starts_with(b"refs/tags/") {
            continue;
        }
        if merge.contains(&reference.name) && reference.name == b"HEAD" {
            listed.push(reference);
            sources.push(reference);
            refs.push(reference);
            continue;
        }
        if pinned {
            // No opportunistic configured tracking ref for an object ID.
        } else if let Some(short) = reference.name.strip_prefix(b"refs/heads/") {
            let integrated = Some(short) == branch;
            if integrated {
                integration_target = Some(new);
                // An unchanged tracking tip needs no new pack. The normal
                // mapping below requests it when the destination changed.
                fetch_ref |= !specs.iter().any(|spec| {
                    spec.destination(&reference.name)
                        .is_some_and(|name| local.get(&name) == Some(&new))
                });
            }
            if !explicit || integrated {
                for spec in &specs {
                    if let Some(name) = spec.destination(&reference.name) {
                        let name = if prefetch { prefetch_ref(&name) } else { name };
                        targets.insert(name, true);
                    }
                }
            }
            // A configured merge source can lie outside a narrow fetch
            // mapping. Fetch it for FETCH_HEAD without inventing a ref.
            if merge.contains(&reference.name) && targets.is_empty() {
                fetch_ref = true;
            }
            if !chosen
                && (merge.contains(&reference.name)
                    || (!explicit && !prefetch && !targets.is_empty()))
            {
                listed.push(reference);
            }
        } else if !prefetch && reference.name.starts_with(b"refs/tags/") {
            if !explicit
                && requested.is_empty()
                && specs
                    .iter()
                    .any(|spec| spec.destination(&reference.name).is_some())
            {
                targets.insert(reference.name.clone(), true);
                listed.push(reference);
            } else if fetch.tags {
                fetch_ref = true;
                if !chosen {
                    listed.push(reference);
                }
                targets.entry(reference.name.clone()).or_insert(fetch.force);
            } else if !chosen
                && !local.contains_key(&reference.name)
                && let Some(reader) = &mut tag_reader
            {
                // A tag created after the last fetch may point to an
                // object we already have, even on a no-op branch fetch.
                if reader.contains_local(reference.peeled.unwrap_or(new).oid())? {
                    targets.insert(reference.name.clone(), false);
                } else {
                    optional_tags.push(reference);
                }
            }
        }
        let mut matched_existing = false;
        for (name, force) in targets {
            if validate_refname(&name).is_err() {
                return Err(Error::Protocol("invalid fetch destination"));
            }
            if name.starts_with(b"refs/heads/") {
                if reference.name != b"HEAD" && !reference.name.starts_with(b"refs/heads/") {
                    return Err(Error::Protocol(
                        "local branches require a remote branch source",
                    ));
                }
                if repo.inner.git_dir() != repo.inner.common_dir()
                    || repo.inner.shared().lstat(b"worktrees")?.is_some()
                {
                    return Err(Error::Protocol(
                        "fetch into branches with linked worktrees is unsupported",
                    ));
                }
                if !repo.is_bare() && repo.inner.head_reference()?.0.as_ref() == Some(&name) {
                    return Err(Error::Protocol("fetch would change the checked-out branch"));
                }
                if !force {
                    require_ff.insert(name.clone());
                }
            }
            if !destinations.insert(name.clone()) {
                return Err(Error::Protocol("ambiguous remote tracking refspecs"));
            }
            let old = local.get(&name).copied();
            if !noop
                && (peer.legacy() || matches!(peer, Peer::Network(..) | Peer::Local(..)))
                && reference.name.starts_with(b"refs/heads/")
                && let Some(id) = old
            {
                prior_tips.insert(id.oid());
            }
            if old == Some(new) {
                matched_existing = true;
            } else {
                if name.starts_with(b"refs/tags/") && old.is_some() && !force {
                    rejected_tag = true;
                    continue;
                }
                fetch_ref = true;
                updates.insert(
                    name.clone(),
                    RefEdit {
                        name,
                        action: RefAction::Set(new),
                        expected: expectation(old),
                    },
                );
            }
            fetch_ref |= depth != Depth::Keep;
        }
        if fetch_ref {
            refs.push(reference);
        } else if matched_existing {
            let branch = reference.name.starts_with(b"refs/heads/");
            *unchanged.entry(new.oid()).or_insert(false) |= branch;
        }
    }
    drop(tag_reader);
    drop(tag_db);
    if requested
        .iter()
        .zip(found)
        .any(|(spec, found)| !spec.negative && !spec.source.contains(&b'*') && !found)
    {
        return Err(Error::Protocol("remote ref not advertised"));
    }
    if branch.is_some() && integration_target.is_none() {
        return Err(Error::Protocol("remote branch not advertised"));
    }
    if fetch.prune {
        if requested.is_empty() && remote_name.is_some() {
            plan_prune(&local, &announced, &specs, &mut updates, prefetch);
        } else if !requested.is_empty() {
            // Prune only destinations covered by this invocation, including
            // literal URL fetches. Exclusions apply on the source side.
            let excluded: std::sync::Arc<[_]> = requested
                .iter()
                .filter(|s| s.negative)
                .map(|s| s.source)
                .collect();
            let explicit: Vec<_> = requested
                .iter()
                .filter_map(|s| {
                    Some(TrackingSpec {
                        source: s.source,
                        target: s.target?,
                        excluded: excluded.clone(),
                    })
                })
                .collect();
            plan_prune(&local, &announced, &explicit, &mut updates, false);
        }
    }
    if updates.values().any(|edit| {
        edit.name.starts_with(b"refs/heads/") && matches!(edit.action, RefAction::Delete)
    }) && (repo.inner.git_dir() != repo.inner.common_dir()
        || repo.inner.shared().lstat(b"worktrees")?.is_some())
    {
        return Err(Error::Protocol(
            "fetch into branches with linked worktrees is unsupported",
        ));
    }
    // Detect D/F collisions before a reflog path or ref lock is created.
    for name in updates.keys() {
        if name.iter().enumerate().any(|(i, b)| {
            *b == b'/' && (local.contains_key(&name[..i]) || updates.contains_key(&name[..i]))
        }) {
            return Err(Error::Rejected(
                "fetch destination conflicts with an existing ref",
            ));
        }
        let prefix = [name.as_slice(), b"/"].concat();
        if local
            .range(prefix.clone()..)
            .next()
            .is_some_and(|(n, _)| n.starts_with(&prefix))
        {
            return Err(Error::Rejected(
                "fetch destination conflicts with an existing ref",
            ));
        }
    }
    // A matching ref alone cannot vouch for its target. Check only selected,
    // unchanged mappings, sharing packed lookups in object-id order.
    if !unchanged.is_empty() {
        let db = repo.inner.local_object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        for (id, branch) in unchanged {
            options.cancellation.check()?;
            let kind = match reader.packed_kind(id)? {
                Some(kind) => kind,
                None => reader.read(id)?.kind,
            };
            if branch && kind != rgit_kernel::oid::ObjectKind::Commit {
                return Err(Error::Protocol("branch reference does not name a commit"));
            }
        }
    }
    let bundle_enabled = match options.bundle_uri {
        Some(enabled) => enabled,
        None => match &stack {
            Some(settings) => settings
                .iter()
                .rev()
                .map(|s| &s.entry)
                .find(|e| {
                    e.section.as_ref() == b"transfer"
                        && e.subsection.is_none()
                        && e.name == b"bundleuri"
                })
                .map(crate::store::config::boolean)
                .transpose()?
                .unwrap_or(false),
            None => repo.config_bool("transfer.bundleuri")?.unwrap_or(false),
        },
    };
    let bundles = bundle_uri::plan(
        &mut peer,
        None,
        !prefetch && !fetch.dry_run && bundle_enabled && fsck.is_none(),
        filter.as_ref(),
    )?;
    if !bundles.is_empty()
        && (depth != Depth::Keep || !shallow::read(repo, repo.inner.shared())?.is_empty())
    {
        return Err(Error::Protocol("bundle seeding requires complete history"));
    }
    let mut haves = bundle_uri::seed(repo, &root, bundles, options, remote_name.as_deref(), None)?;
    // An unfiltered peer can omit the entire closure of a have. A partial
    // clone cannot promise that closure, even for a readable local commit.
    if filter.is_none() && promisor::configured(&repo.inner) && matches!(peer, Peer::Network(..)) {
        haves.clear();
    } else if !noop
        && !refs.is_empty()
        && matches!(peer, Peer::Local(..))
        && filter.is_none()
        && depth == Depth::Keep
        && !promisor::configured(&repo.inner)
    {
        // Local peers can select the exact difference in one pass. The
        // receiver still validates every omitted dependency before publishing.
        // For shallow local receivers, `receive()` checks that every persisted
        // shallow boundary is present locally and unchanged before trusting
        // these haves. Always include HEAD and explicitly updated ref tips
        // first so large multi-thousand-ref repos never truncate the active
        // branch out of haves, and verify each candidate exists locally as a
        // commit so a dangling local ref cannot exclude a server-known object.
        let db = repo.inner.local_object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        let mut offer_commit = |id: rgit_kernel::oid::Oid| -> Result<(), Error> {
            options.cancellation.check()?;
            if haves.contains(&id) {
                return Ok(());
            }
            let kind = match reader.packed_kind(id)? {
                Some(kind) => kind,
                None => match reader.read(id) {
                    Ok(object) => object.kind,
                    Err(crate::store::Error::MissingObject(missing)) if missing == id => {
                        return Ok(());
                    }
                    Err(error) => return Err(error.into()),
                },
            };
            if kind == rgit_kernel::oid::ObjectKind::Commit {
                haves.insert(id);
            }
            Ok(())
        };
        if let Some(head) = repo.inner.head_id()? {
            offer_commit(head)?;
        }
        for entry in updates.values() {
            if let RefExpectation::MustEqual(id) = entry.expected {
                offer_commit(id.oid())?;
            }
        }
        for &id in prior_tips.iter().take(4_096) {
            offer_commit(id)?;
        }
        if branch.is_some() {
            // Pulling a new tracking branch can still share the current
            // branch's history. Offer published local tips just as for a
            // network peer, retaining the receiver's snapshot validation.
            for id in local
                .iter()
                .filter(|(name, _)| name.starts_with(b"refs/heads/"))
                .map(|(_, id)| id.oid())
                .take(4_096)
            {
                offer_commit(id)?;
            }
        }
    } else if !noop && !refs.is_empty() && matches!(peer, Peer::Network(..)) {
        // Prefer HEAD and the tips of changed branches before arbitrary branch
        // sets so repositories with >512 refs never drop the active branch.
        let mut priority_tips: Vec<rgit_kernel::oid::Oid> = Vec::new();
        let mut queued_seed = BTreeSet::new();
        let mut push_priority = |id: rgit_kernel::oid::Oid| {
            if queued_seed.insert(id) {
                priority_tips.push(id);
            }
        };
        if let Some(head) = repo.inner.head_id()? {
            push_priority(head);
        }
        let mut has_updated_prior_tip = false;
        for entry in updates.values() {
            if let RefExpectation::MustEqual(id) = entry.expected
                && prior_tips.contains(&id.oid())
            {
                has_updated_prior_tip = true;
                push_priority(id.oid());
            }
        }
        let mut tips = BTreeSet::new();
        if !has_updated_prior_tip
            || updates
                .values()
                .any(|e| matches!(e.expected, RefExpectation::MustNotExist))
        {
            tips.extend(
                local
                    .iter()
                    .filter(|(name, _)| name.starts_with(b"refs/heads/"))
                    .map(|(_, id)| id.oid()),
            );
            tips.extend(prior_tips.iter().copied().take(128));
        }
        let cuts = shallow::read(repo, repo.inner.shared())?;
        let db = repo.inner.local_object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        // Walk first parents within a fixed work budget. Skipping
        // progressively spaces the offers along each branch, while
        // always including the previous tip. Respect local shallow cuts.
        let mut pending: std::collections::VecDeque<_> = std::collections::VecDeque::new();
        for id in priority_tips {
            if pending.len() >= 512 {
                break;
            }
            pending.push_back((id, 0usize));
        }
        for id in tips {
            if pending.len() >= 512 {
                break;
            }
            if queued_seed.insert(id) {
                pending.push_back((id, 0usize));
            }
        }
        let mut seen = BTreeSet::new();
        while let Some((id, distance)) = pending.pop_front() {
            if seen.len() >= 512 {
                break;
            }
            if !seen.insert(id) {
                continue;
            }
            let object = match reader.read(id) {
                Ok(object) if object.kind == rgit_kernel::oid::ObjectKind::Commit => object,
                Ok(_) | Err(crate::store::Error::MissingObject(_)) => {
                    // A previously offered child may depend on this commit.
                    // Request full closure and disable common-tip cutoffs.
                    haves.clear();
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            if !skipping || distance == 0 || distance.is_power_of_two() {
                haves.insert(id);
            }
            if distance < 31
                && !cuts.contains(&id)
                && let Some(parent) = crate::graph::commit_parents(&object.data, id.kind())?.first()
            {
                pending.push_back((parent.oid(), distance + 1));
            }
        }
    }
    // Explicit refspecs do not request HEAD in Git's v2 fetch. Our
    // advertisement is broader, so do not infer a default from those.
    let remote_head = if !prefetch
        && !explicit
        && !fetch.dry_run
        && requested.is_empty()
        && let Some(name) = remote_name.as_deref()
    {
        let entries: Box<dyn Iterator<Item = &crate::store::config::Entry> + '_> = match &stack {
            Some(stack) => Box::new(stack.iter().map(|s| &s.entry)),
            None => Box::new(super::configuration(repo)),
        };
        plan_remote_head(name, &announced, &specs, entries)?
    } else {
        None
    };
    let tags = tag_differences(&local, &announced.refs);
    let log = (!prefetch)
        .then(|| -> Result<_, Error> {
            Ok(LogPlan {
                dry_run: fetch.dry_run,
                require_ff,
                committer: log_identity(repo)?,
                action: options.reflog_action.as_deref().unwrap_or(b"fetch"),
            })
        })
        .transpose()?;
    let mut changes = receive(
        repo,
        &mut peer,
        &root,
        Receive {
            private_clone: false,
            refs,
            optional_tags,
            updates,
            depth,
            update_shallow: fetch.update_shallow,
            filter: filter.as_ref().zip(remote_name.as_deref()),
            haves,
            copy_local_pack: None,
            log,
            fsck: fsck.as_ref(),
        },
    )?;
    let updates = changes
        .iter()
        .map(|change| change.name.clone())
        .collect::<Vec<_>>();
    let mut fetch_head = Vec::new();
    if !prefetch {
        // Tags followed with the fetched history are recorded after the
        // refs the request named, as Git records them.
        if !requested.is_empty() {
            listed.sort_by_key(|r| selected.get(&r.name).copied().unwrap_or(usize::MAX));
        }
        if follow_tags && !fetch.tags && !explicit {
            let mut followed: BTreeSet<_> = updates.iter().map(Vec::as_slice).collect();
            for reference in &listed {
                followed.remove(reference.name.as_slice());
            }
            for reference in &announced.refs {
                if reference.name.starts_with(b"refs/tags/")
                    && followed.contains(reference.name.as_slice())
                {
                    listed.push(reference);
                }
            }
        }
        let mut later = Vec::new();
        for reference in listed {
            let Some(id) = reference.id else { continue };
            let entry = FetchHeadEntry {
                id,
                name: reference.name.clone(),
                for_merge: if requested.is_empty() {
                    merge.contains(&reference.name)
                } else {
                    selected.contains_key(&reference.name)
                },
            };
            if entry.for_merge {
                fetch_head.push(entry);
            } else {
                later.push(entry);
            }
        }
        fetch_head.extend(later);
        if !fetch.dry_run && !fetch.no_write_fetch_head {
            write_fetch_head(repo, &fetch_head, &url, fetch.append)?;
        }
    }
    if rejected_tag {
        return Err(Error::Rejected("would clobber existing tag"));
    }
    if let Some(RemoteHeadPlan {
        name,
        target,
        expected,
        always,
    }) = remote_head
        && repo.inner.exact_ref_id(&target)? == Some(expected.oid())
        && repo
            .symbolic_reference_with_mode(&name, false, false)?
            .as_deref()
            != Some(&target)
        && (always
            || (repo.inner.exact_ref_id(&name)?.is_none()
                && repo
                    .symbolic_reference_with_mode(&name, false, false)?
                    .is_none()))
    {
        write::failpoint("transport.remote-head-planned")?;
        let log = if repo.tracking_reflog_enabled(&name)? {
            Some(write::RefLog {
                committer: log_identity(repo)?,
                message: b"fetch".to_vec(),
            })
        } else {
            None
        };
        repo.edit_symbolic_ref_checked(
            &name,
            Some(&target),
            log.as_ref(),
            Some((expected, !always)),
        )?;
    }
    if let Some(head) = upstream_head {
        let source = match sources.as_slice() {
            [source] if !requested.is_empty() => Some(source.name.as_slice()),
            [] if explicit => fetch_head
                .iter()
                .find(|entry| entry.for_merge)
                .map(|entry| entry.name.as_slice()),
            _ => None,
        };
        if let Some(source) = source.filter(|s| s.starts_with(b"refs/heads/") || *s == b"HEAD") {
            repo.record_fetch_upstream(&head, remote, source)?;
        }
    }
    let null = ObjectId::null(repo.object_hash());
    changes.extend(sources.into_iter().filter_map(|source| {
        Some(FetchChange {
            name: b"FETCH_HEAD".to_vec(),
            old: null,
            new: source.id?,
            kind: FetchChangeKind::Created,
        })
    }));
    changes.sort_by_key(|change| {
        if matches!(change.kind, FetchChangeKind::Pruned) {
            0
        } else if change.name == b"FETCH_HEAD" {
            1
        } else {
            2
        }
    });
    Ok((
        FetchOutcome {
            changes,
            updated: updates,
            tags,
            fetch_head,
        },
        integration_target,
    ))
}

struct RemoteHeadPlan {
    name: Vec<u8>,
    target: Vec<u8>,
    expected: ObjectId,
    always: bool,
}

fn plan_remote_head<'a>(
    remote: &[u8],
    announced: &RemoteRefs,
    specs: &[TrackingSpec<'_>],
    entries: impl Iterator<Item = &'a crate::store::config::Entry>,
) -> Result<Option<RemoteHeadPlan>, Error> {
    let mut global = None;
    let mut specific = None;
    for entry in entries.filter(|e| e.name == b"followremotehead") {
        if entry.section.as_ref() == b"remote" && entry.subsection.as_deref() == Some(remote) {
            specific = entry.value.as_deref();
        } else if entry.section.as_ref() == b"fetch" && entry.subsection.is_none() {
            global = entry.value.as_deref();
        }
    }
    let policy = specific.or(global).unwrap_or(b"create");
    if policy.eq_ignore_ascii_case(b"never") {
        return Ok(None);
    }
    let Some(head) = announced.refs.iter().find(|r| r.name == b"HEAD") else {
        return Ok(None);
    };
    let (Some(source), Some(expected)) = (head.symref_target.as_deref(), head.id) else {
        return Ok(None);
    };
    let Some(branch) = source.strip_prefix(b"refs/heads/") else {
        return Ok(None);
    };
    let prefix = tracking_prefix(remote)?;
    let name = [prefix.as_slice(), b"HEAD"].concat();
    let target = [prefix.as_slice(), branch].concat();
    if target == name
        || validate_refname(&target).is_err()
        || !specs
            .iter()
            .any(|spec| spec.destination(source).as_ref() == Some(&target))
        || !announced
            .refs
            .iter()
            .any(|r| r.name == source && r.id == Some(expected))
    {
        return Ok(None);
    }
    Ok(Some(RemoteHeadPlan {
        name,
        target,
        expected,
        always: policy.eq_ignore_ascii_case(b"always"),
    }))
}

/// Advertised names that a later merge of `FETCH_HEAD` integrates.
fn merge_candidates(
    repo: &Repository,
    remote: Option<&[u8]>,
    integrate: Option<&[u8]>,
) -> Result<BTreeSet<Vec<u8>>, Error> {
    let mut names = BTreeSet::new();
    if let Some(short) = integrate {
        names.insert([b"refs/heads/".as_slice(), short].concat());
        return Ok(names);
    }
    let (Some(remote), (Some(head), _)) = (remote, repo.inner.head_reference()?) else {
        return Ok(names);
    };
    let Some(current) = head.strip_prefix(b"refs/heads/") else {
        return Ok(names);
    };
    let setting = |key: &[u8]| {
        super::configuration(repo)
            .filter(|entry| {
                entry.section.as_ref() == b"branch"
                    && entry.subsection.as_deref() == Some(current)
                    && entry.name == key
            })
            .filter_map(|entry| entry.value.clone())
            .collect::<Vec<_>>()
    };
    if setting(b"remote").last().map(Vec::as_slice) != Some(remote) {
        return Ok(names);
    }
    for merge in setting(b"merge") {
        names.insert(if merge.starts_with(b"refs/") {
            merge
        } else {
            [b"refs/heads/".as_slice(), &merge].concat()
        });
    }
    Ok(names)
}

/// The `FETCH_HEAD` source spelling: trailing slashes and `.git` removed.
pub(super) fn fetch_head_url(url: &[u8]) -> &[u8] {
    fn trim(mut url: &[u8]) -> &[u8] {
        while url.len() > 1 && url.ends_with(b"/") {
            url = &url[..url.len() - 1];
        }
        url
    }
    let url = trim(url);
    trim(
        url.strip_suffix(b".git")
            .filter(|rest| !rest.is_empty())
            .unwrap_or(url),
    )
}

/// Serialize `FETCH_HEAD` records with LF line endings on every platform.
pub fn format_fetch_head(entries: &[FetchHeadEntry], url: &[u8]) -> Vec<u8> {
    let url = fetch_head_url(url);
    let mut out = Vec::new();
    for entry in entries {
        out.extend_from_slice(entry.id.to_string().as_bytes());
        out.push(b'\t');
        if !entry.for_merge {
            out.extend_from_slice(b"not-for-merge");
        }
        out.push(b'\t');
        let name = entry.name.as_slice();
        let (kind, short): (&[u8], &[u8]) = if name == b"HEAD" {
            (b"", b"")
        } else if let Some(short) = name.strip_prefix(b"refs/heads/") {
            (b"branch ", short)
        } else if let Some(short) = name.strip_prefix(b"refs/tags/") {
            (b"tag ", short)
        } else if let Some(short) = name.strip_prefix(b"refs/remotes/") {
            (b"remote-tracking branch ", short)
        } else {
            (b"", name)
        };
        if !short.is_empty() {
            out.extend_from_slice(kind);
            out.push(b'\'');
            out.extend_from_slice(short);
            out.extend_from_slice(b"' of ");
        }
        out.extend_from_slice(url);
        out.push(b'\n');
    }
    out
}

/// Publish `FETCH_HEAD` in this worktree's Git directory through a lock,
/// after the fetched objects and remote-tracking refs are visible.
fn write_fetch_head(
    repo: &Repository,
    entries: &[FetchHeadEntry],
    url: &[u8],
    append: bool,
) -> Result<(), Error> {
    let bytes = format_fetch_head(entries, url);
    let mut lock = LockFile::acquire_at(
        repo.inner.git_anchor(),
        b"FETCH_HEAD",
        crate::fsx::FsyncComponent::Reference,
    )?;
    if append
        && let Some(previous) = crate::store::read_optional(
            repo.inner.git_anchor(),
            b"FETCH_HEAD",
            crate::store::METADATA_LIMIT,
        )?
    {
        lock.write_all(&previous)?;
    }
    lock.write_all(&bytes)?;
    lock.sync_content()?;
    write::failpoint("transport.fetch-head-before-rename")?;
    lock.publish_synced()?;
    Ok(())
}

struct LogPlan<'a> {
    dry_run: bool,
    require_ff: BTreeSet<Vec<u8>>,
    committer: write::Signature,
    action: &'a [u8],
}

/// Reflog identity: committer environment, then repository configuration.
pub(super) fn log_identity(repo: &Repository) -> Result<write::Signature, Error> {
    let value = |env: &str, key: &str, default: &[u8]| -> Result<Vec<u8>, Error> {
        let value = match crate::environment::var_os(env) {
            Some(value) => write::native_bytes(&value)?,
            None => repo
                .config_value(key)
                .map(<[u8]>::to_vec)
                .unwrap_or_else(|| default.to_vec()),
        };
        if value.is_empty() || value.iter().any(|byte| b"\0\n\r<>".contains(byte)) {
            return Err(Error::Protocol("invalid reflog identity"));
        }
        Ok(value)
    };
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| Error::Protocol("system clock precedes the Unix epoch"))?
        .as_secs();
    Ok(write::Signature {
        name: value("GIT_COMMITTER_NAME", "user.name", b"rgit")?,
        email: value("GIT_COMMITTER_EMAIL", "user.email", b"rgit@localhost")?,
        seconds: i64::try_from(seconds).map_err(|_| Error::Protocol("reflog time overflow"))?,
        offset_minutes: 0,
    })
}

/// Git's fetch reflog messages: `storing head`, `fast-forward` or
/// `forced-update` for branches, and `storing tag` for new tags.
fn reflog_messages(
    repo: &Repository,
    updates: &BTreeMap<Vec<u8>, RefEdit>,
    ancestry: &super::quarantine::Ancestry,
    log: &LogPlan<'_>,
    changes: &mut Vec<FetchChange>,
) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, Error> {
    let action = log.action;
    let mut messages = BTreeMap::new();
    let mut reader = None;
    let mut local_parents = super::quarantine::Ancestry::new();
    for edit in updates.values() {
        let old = match edit.expected {
            RefExpectation::MustEqual(old) => old,
            RefExpectation::MustNotExist => ObjectId::null(repo.object_hash()),
            RefExpectation::Any => continue,
        };
        let RefAction::Set(new) = edit.action else {
            changes.push(FetchChange {
                name: edit.name.clone(),
                old,
                new: ObjectId::null(repo.object_hash()),
                kind: FetchChangeKind::Pruned,
            });
            continue;
        };
        let tag = edit.name.starts_with(b"refs/tags/");
        let (kind, message): (FetchChangeKind, &[u8]) = match edit.expected {
            RefExpectation::MustNotExist if tag => (FetchChangeKind::Created, b"storing tag"),
            RefExpectation::MustNotExist => (FetchChangeKind::Created, b"storing head"),
            RefExpectation::MustEqual(_) if tag => (FetchChangeKind::TagUpdate, b"updating tag"),
            RefExpectation::MustEqual(old) => {
                let session = match &mut reader {
                    Some(session) => session,
                    None => reader.insert(crate::store::odb::ReadSession::new(
                        repo.inner.local_object_database()?,
                    )),
                };
                if descends_with(session, ancestry, &mut local_parents, old.oid(), new.oid())? {
                    (FetchChangeKind::FastForward, b"fast-forward")
                } else if log.require_ff.contains(&edit.name) {
                    return Err(Error::Rejected("non-fast-forward branch fetch"));
                } else {
                    (FetchChangeKind::Forced, b"forced-update")
                }
            }
            RefExpectation::Any => continue,
        };
        changes.push(FetchChange {
            name: edit.name.clone(),
            old,
            new,
            kind,
        });
        messages.insert(edit.name.clone(), [action, b": ", message].concat());
    }
    Ok(messages)
}

/// Whether `new` reaches `old` through commit parents found in the fetched
/// pack or the local object store. Missing (shallow) parents end a path.
pub(super) fn descends(
    db: &crate::store::odb::ObjectDatabase,
    ancestry: &super::quarantine::Ancestry,
    old: rgit_kernel::oid::Oid,
    new: rgit_kernel::oid::Oid,
) -> Result<bool, Error> {
    descends_with(
        &mut crate::store::odb::ReadSession::new(db),
        ancestry,
        &mut Default::default(),
        old,
        new,
    )
}

fn descends_with<D: std::borrow::Borrow<crate::store::odb::ObjectDatabase>>(
    reader: &mut crate::store::odb::ReadSession<D>,
    ancestry: &super::quarantine::Ancestry,
    local: &mut super::quarantine::Ancestry,
    old: rgit_kernel::oid::Oid,
    new: rgit_kernel::oid::Oid,
) -> Result<bool, Error> {
    let budget = crate::GraphLimits::default().max_commits;
    let mut pending = vec![new];
    let mut seen = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if id == old {
            return Ok(true);
        }
        if !seen.insert(id) {
            continue;
        }
        if seen.len() > budget {
            // Treat an unproven fast-forward conservatively. A local branch
            // destination will require an explicit force in this case.
            return Ok(false);
        }
        if let Some(parents) = ancestry.get(&id).or_else(|| local.get(&id)) {
            pending.extend(parents.iter().copied());
            continue;
        }
        let object = match reader.read(id) {
            Ok(object) => object,
            Err(crate::store::Error::MissingObject(_)) => continue,
            Err(error) => return Err(error.into()),
        };
        if object.kind != rgit_kernel::oid::ObjectKind::Commit {
            return Ok(false);
        }
        let parents: Vec<_> = crate::graph::commit_parents(&object.data, id.kind())?
            .into_iter()
            .map(ObjectId::oid)
            .collect();
        pending.extend(parents.iter().copied());
        if local.len() < budget {
            local.insert(id, parents);
        }
    }
    Ok(false)
}

pub(super) fn depth_request<'a>(
    depth: Option<NonZeroU32>,
    deepen: Option<NonZeroU32>,
    cut: shallow::ShallowCut<'a>,
    unshallow: bool,
) -> Result<Depth<'a>, Error> {
    let depth = match (depth, deepen, cut.depth(), unshallow) {
        (None, None, cut, false) => cut,
        (Some(n), None, Depth::Keep, false) => Depth::Limit(n),
        (None, Some(n), Depth::Keep, false) => Depth::Relative(n),
        (None, None, Depth::Keep, true) => Depth::Complete,
        _ => return Err(Error::Protocol("conflicting shallow-history options")),
    };
    match depth {
        Depth::Limit(n) | Depth::Relative(n) if n.get() >= i32::MAX as u32 => {
            Err(Error::Protocol("depth exceeds Git's finite depth range"))
        }
        Depth::Cut(cut)
            if cut.since.is_some_and(|seconds| seconds < 0)
                || cut.exclude.len() > 256
                || cut.exclude.iter().any(|rev| {
                    rev.is_empty()
                        || rev.len() > 4096
                        || !rev
                            .iter()
                            .copied()
                            .all(rgit_kernel::transport::shallow_revision_byte)
                }) =>
        {
            Err(Error::Protocol("invalid shallow revision or time limit"))
        }
        Depth::Keep | Depth::Limit(_) | Depth::Relative(_) | Depth::Cut(_) | Depth::Complete => {
            Ok(depth)
        }
    }
}

fn tag_edit(reference: &RemoteRef, id: ObjectId) -> RefEdit {
    RefEdit {
        name: reference.name.clone(),
        action: RefAction::Set(id),
        expected: RefExpectation::MustNotExist,
    }
}

/// A command-line fetch source may select a ref solely for FETCH_HEAD.
/// A local branch destination requires a branch source and HEAD protection.
struct FetchSpec<'a> {
    source: &'a [u8],
    target: Option<&'a [u8]>,
    negative: bool,
    force: bool,
}
pub(super) fn substitute(pattern: &[u8], capture: &[u8]) -> Vec<u8> {
    match pattern.iter().position(|&b| b == b'*') {
        Some(i) => [&pattern[..i], capture, &pattern[i + 1..]].concat(),
        None => pattern.to_vec(),
    }
}
impl<'a> FetchSpec<'a> {
    fn parse(raw: &'a [u8], hash: HashKind) -> Result<Self, Error> {
        let negative = raw.starts_with(b"^");
        let force = raw.starts_with(b"+");
        let raw = if force || negative { &raw[1..] } else { raw };
        let mut fields = raw.splitn(2, |&b| b == b':');
        let source = fields.next().unwrap_or_default();
        let target = fields.next();
        let sample = substitute(source, b"sample");
        let valid_source = if sample.starts_with(b"refs/") {
            sample
        } else {
            [b"refs/heads/".as_slice(), &sample].concat()
        };
        if source.is_empty()
            || validate_refname(&valid_source).is_err()
            || (negative
                && (target.is_some()
                    || (source.len() == hash.byte_len() * 2
                        && source.iter().all(u8::is_ascii_hexdigit))))
            || (!negative && source.contains(&b'*') != target.is_some_and(|t| t.contains(&b'*')))
            || target.is_some_and(|t| {
                !t.is_empty()
                    && (!(t.starts_with(b"refs/remotes/")
                        || t.starts_with(b"refs/tags/")
                        || t.starts_with(b"refs/namespaces/")
                        || t.starts_with(b"refs/heads/"))
                        || validate_refname(&substitute(t, b"sample")).is_err())
            })
        {
            return Err(Error::Protocol("invalid or unsupported fetch refspec"));
        }
        Ok(Self {
            source,
            target: target.filter(|s| !s.is_empty()),
            negative,
            force,
        })
    }
    fn capture<'b>(&self, name: &'b [u8]) -> Option<&'b [u8]> {
        // Positive shorthand resolves to a branch or tag. Exclusions
        // match the advertised ref name literally, without DWIM expansion.
        let name = if self.negative || self.source.starts_with(b"refs/") || self.source == b"HEAD" {
            name
        } else {
            name.strip_prefix(b"refs/heads/")
                .or_else(|| name.strip_prefix(b"refs/tags/"))?
        };
        capture(self.source, name)
    }
}

pub(super) fn capture<'a>(pattern: &[u8], name: &'a [u8]) -> Option<&'a [u8]> {
    if let Some(i) = pattern.iter().position(|&b| b == b'*') {
        name.strip_prefix(&pattern[..i])?
            .strip_suffix(&pattern[i + 1..])
    } else {
        (name == pattern).then_some(b"")
    }
}

pub(super) struct TrackingSpec<'a> {
    source: &'a [u8],
    target: &'a [u8],
    excluded: std::sync::Arc<[&'a [u8]]>,
}

impl TrackingSpec<'_> {
    fn excludes(&self, name: &[u8]) -> bool {
        self.excluded
            .iter()
            .any(|spec| capture(spec, name).is_some())
    }
    pub(super) fn destination(&self, source: &[u8]) -> Option<Vec<u8>> {
        let matched = capture(self.source, source)?;
        (!self.excludes(source)).then(|| substitute(self.target, matched))
    }

    pub(super) fn source_of(&self, tracking: &[u8]) -> Option<Vec<u8>> {
        let name = substitute(self.source, capture(self.target, tracking)?);
        (!self.excludes(&name)).then_some(name)
    }

    pub(super) fn literal_source(&self) -> Option<&[u8]> {
        (!self.source.contains(&b'*') && !self.excludes(self.source)).then_some(self.source)
    }

    pub(super) fn tracks(&self, target: &[u8]) -> bool {
        self.source_of(target).is_some()
    }
}

pub(super) fn tracking_specs<'a>(
    repo: &'a Repository,
    remote: &[u8],
) -> Result<Vec<TrackingSpec<'a>>, Error> {
    let mut positive = Vec::new();
    let mut excluded = Vec::new();
    for entry in super::configuration(repo).filter(|entry| {
        entry.section.as_ref() == b"remote"
            && entry.subsection.as_deref() == Some(remote)
            && entry.name == b"fetch"
    }) {
        let spec = FetchSpec::parse(
            entry.value.as_deref().unwrap_or_default(),
            repo.object_hash(),
        )?;
        let tag = spec.source.starts_with(b"refs/tags/")
            && !spec.source.contains(&b'*')
            && spec.target == Some(spec.source)
            && spec.force;
        if !tag && !spec.source.starts_with(b"refs/heads/") {
            return Err(Error::Protocol("unsupported remote tracking refspec"));
        }
        if spec.negative {
            excluded.push(spec.source);
        } else {
            let target = spec
                .target
                .filter(|t| tag || t.starts_with(b"refs/remotes/"))
                .ok_or(Error::Protocol("unsupported remote tracking refspec"))?;
            positive.push((spec.source, target));
        }
    }
    let excluded: std::sync::Arc<[_]> = excluded.into();
    Ok(positive
        .into_iter()
        .map(|(source, target)| TrackingSpec {
            source,
            target,
            excluded: excluded.clone(),
        })
        .collect())
}

fn plan_prune(
    local: &BTreeMap<Vec<u8>, ObjectId>,
    announced: &RemoteRefs,
    specs: &[TrackingSpec<'_>],
    edits: &mut BTreeMap<Vec<u8>, RefEdit>,
    prefetch: bool,
) {
    let present: BTreeSet<_> = announced
        .refs
        .iter()
        .filter(|reference| reference.id.is_some())
        .flat_map(|reference| {
            specs
                .iter()
                .filter_map(|spec| spec.destination(&reference.name))
        })
        .map(|name| if prefetch { prefetch_ref(&name) } else { name })
        .collect();
    for (name, &id) in local {
        let target = if prefetch {
            name.strip_prefix(b"refs/prefetch/")
                .map(|suffix| [b"refs/".as_slice(), suffix].concat())
        } else {
            Some(name.clone())
        };
        if target.is_some_and(|target| specs.iter().any(|spec| spec.tracks(&target)))
            && !name.ends_with(b"/HEAD")
            && !present.contains(name)
        {
            edits.insert(
                name.clone(),
                RefEdit {
                    name: name.clone(),
                    action: RefAction::Delete,
                    expected: expectation(Some(id)),
                },
            );
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullPolicy {
    FastForwardOnly,
    Merge,
    Rebase,
}

pub fn pull(
    repo: &super::TransportRepository,
    remote: Option<&[u8]>,
    branch: Option<&[u8]>,
    policy: PullPolicy,
    request: &crate::write::CommitRequest,
    options: &Options,
) -> Result<crate::write::HistoryOutcome, Error> {
    pull_with_hooks(repo, remote, branch, policy, request, options, None)
}

pub fn pull_with_hooks(
    repo: &super::TransportRepository,
    remote: Option<&[u8]>,
    branch: Option<&[u8]>,
    policy: PullPolicy,
    request: &crate::write::CommitRequest,
    options: &Options,
    hooks: Option<crate::write::CommitHooks<'_>>,
) -> Result<crate::write::HistoryOutcome, Error> {
    pull_checked(
        repo,
        remote,
        branch,
        policy,
        request,
        options,
        PullChecks {
            hooks,
            verifier: None,
        },
    )
}

pub struct PullChecks<'a, 'v> {
    pub hooks: Option<crate::write::CommitHooks<'a>>,
    pub verifier: Option<&'a mut crate::signing::Verifier<'v>>,
}

pub fn pull_checked(
    repo: &super::TransportRepository,
    remote: Option<&[u8]>,
    branch: Option<&[u8]>,
    policy: PullPolicy,
    request: &crate::write::CommitRequest,
    options: &Options,
    checks: PullChecks<'_, '_>,
) -> Result<crate::write::HistoryOutcome, Error> {
    pull_with_settings(
        repo,
        remote,
        branch,
        PullSettings {
            policy,
            fetch: FetchOptions::default(),
            all: false,
            no_ff: false,
            autostash: false,
            merge: Default::default(),
            trailers: Vec::new(),
        },
        request,
        options,
        checks,
    )
}

pub struct PullSettings<'a> {
    pub policy: PullPolicy,
    pub fetch: FetchOptions<'a>,
    pub all: bool,
    pub no_ff: bool,
    pub autostash: bool,
    pub merge: write::MergeSettings,
    pub trailers: Vec<Vec<u8>>,
}

/// Integrate the selected tip from this transfer, even when FETCH_HEAD also
/// contains previous fetches, tags or branches marked not-for-merge.
pub fn pull_with_settings(
    repo: &super::TransportRepository,
    remote: Option<&[u8]>,
    branch: Option<&[u8]>,
    settings: PullSettings<'_>,
    request: &write::CommitRequest,
    options: &Options,
    checks: PullChecks<'_, '_>,
) -> Result<write::HistoryOutcome, Error> {
    let _fsync = repo.0.enter_fsync_policy()?;
    let policy = settings.policy;
    if policy == PullPolicy::Rebase
        && (settings.merge.squash.is_some()
            || settings.merge.strategy != write::MergeStrategy::Default
            || settings.merge.no_commit
            || settings.merge.allow_unrelated_histories
            || settings.no_ff)
    {
        return Err(Error::Protocol("incompatible merge options on rebase pull"));
    }
    if settings.all && (remote.is_some() || branch.is_some() || options.set_upstream) {
        return Err(Error::Protocol(
            "pull --all cannot specify a remote, branch or --set-upstream",
        ));
    }
    if settings.merge.squash.is_some() && settings.no_ff {
        return Err(Error::Protocol("merge --squash with --no-ff"));
    }
    let PullChecks { hooks, verifier } = checks;
    if policy == PullPolicy::Rebase && verifier.is_some() {
        return Err(Error::Protocol(
            "signature verification requires a merge-based pull",
        ));
    }
    let local = repo.0.integration_branch()?;
    let setting = |key| {
        local.as_deref().and_then(|name| {
            [repo.0.inner.worktree_config(), Some(repo.0.inner.config())]
                .into_iter()
                .flatten()
                .find_map(|config| config.get(b"branch", Some(name), key)?.value.as_deref())
        })
    };
    let configured_remote = setting(b"remote");
    let remote = remote.or(configured_remote).unwrap_or(b"origin");
    let explicit = branch.is_some();
    let branch = branch
        .or_else(|| {
            (configured_remote == Some(remote))
                .then(|| setting(b"merge"))
                .flatten()
        })
        .or(local.as_deref())
        .ok_or(Error::Protocol(
            "pull requires a remote branch with detached HEAD",
        ))?;
    let short = branch.strip_prefix(b"refs/heads/").unwrap_or(branch);
    let name = [b"refs/heads/".as_slice(), short].concat();
    rgit_kernel::refname::validate_refname(&name).map_err(crate::Error::from)?;
    // Keep the original whole-worktree preflight for an untracked
    // source. Only an incremental, tracked fast-forward can carry edits.
    let mut tracked_ff = false;
    if policy == PullPolicy::FastForwardOnly {
        for spec in tracking_specs(&repo.0, remote)? {
            if let Some(dest) = spec.destination(&name)
                && repo.0.inner.exact_ref_id(&dest)?.is_some()
            {
                tracked_ff = true;
                break;
            }
        }
    }
    repo.0.preflight_integration(
        request,
        policy != PullPolicy::Rebase,
        tracked_ff || settings.autostash,
    )?;
    let mut fetch = settings.fetch;
    if settings.all {
        let super::FetchTargets::Batch(names) =
            super::fetch_targets(repo, super::FetchSelection::All, options)?
        else {
            return Err(Error::Protocol("pull --all requires configured remotes"));
        };
        if !names.iter().any(|name| name == remote) {
            return Err(Error::Protocol("upstream remote excluded from pull --all"));
        }
        for name in names.iter().filter(|name| name.as_slice() != remote) {
            fetch_with(repo, name, fetch, options)?;
            fetch.append = true;
        }
    }
    let children = fetch_children(&repo.0, options)?;
    let (_, target) = fetch_with_heads(
        &repo.0,
        remote,
        fetch,
        options,
        FetchDestination::Integrate(short, explicit),
    )?;
    let target = target
        .ok_or(Error::Protocol("remote branch not advertised"))?
        .to_string();
    if fetch.dry_run {
        return Ok(write::HistoryOutcome::UpToDate);
    }
    fetch_populated(children, false)?;
    let mut request = request.clone();
    if policy == PullPolicy::Merge && request.message.is_empty() {
        let url = super::remote_url(Some(repo), remote, options)?;
        let source = [b"'".as_slice(), short, b"' of ", fetch_head_url(&url)].concat();
        let msg = &mut request.message;
        msg.extend_from_slice(b"Merge branch ");
        msg.extend_from_slice(&source);
        if let Some(local) = local
            .as_deref()
            .filter(|n| *n != b"main" && *n != b"master")
        {
            msg.extend_from_slice(b" into ");
            msg.extend_from_slice(local);
        }
        msg.push(b'\n');
        if let Some(limit) = options.pull_log.filter(|&n| n > 0) {
            let walk = repo.0.rev_list(
                &[
                    crate::BStr::new(target.as_bytes()),
                    crate::BStr::new(b"^HEAD"),
                ],
                &crate::rev_list::RevListOptions {
                    no_merges: true,
                    ..Default::default()
                },
                crate::GraphLimits::default(),
            )?;
            if !walk.commits.is_empty() {
                msg.extend_from_slice(b"\n* ");
                msg.extend_from_slice(&source);
                msg.push(b':');
                if walk.commits.len() > limit {
                    write!(msg, " ({} commits)", walk.commits.len())?;
                }
                msg.push(b'\n');
                let db = repo.0.inner.local_object_database()?;
                let mut reader = crate::store::odb::ReadSession::new(&db);
                for entry in walk.commits.iter().take(limit) {
                    let obj = reader.read(entry.id.oid())?;
                    let commit = crate::log_show::Commit::parse(&obj.data, repo.0.object_hash())?;
                    msg.extend_from_slice(b"  ");
                    msg.extend_from_slice(&crate::log_show::commit_subject(commit.message));
                    msg.push(b'\n');
                }
                if walk.commits.len() > limit {
                    msg.extend_from_slice(b"  ...\n");
                }
            }
        }
    }
    let request = &request;
    let result = match policy {
        PullPolicy::FastForwardOnly | PullPolicy::Merge => {
            let merge_policy = if policy == PullPolicy::FastForwardOnly {
                write::MergePolicy::FastForwardOnly
            } else if settings.no_ff {
                write::MergePolicy::NoFastForward
            } else {
                write::MergePolicy::FastForward
            };
            let merge = || {
                repo.0.merge_heads_with_settings(
                    &[target.as_bytes()],
                    merge_policy,
                    request,
                    hooks,
                    verifier,
                    &settings.merge,
                )
            };
            if settings.autostash {
                repo.0.with_merge_autostash(request, merge)
            } else {
                merge()
            }
        }
        PullPolicy::Rebase => repo.0.rebase_with_hooks(
            crate::write::RebaseOptions {
                upstream: Some(target.as_bytes()),
                autostash: settings.autostash,
                trailers: settings.trailers,
                strategy: settings.merge.options,
                ..Default::default()
            },
            request,
            hooks,
        ),
    };
    let result = result?;
    if options.recurse_submodules {
        repo.0.submodule_update(
            &[],
            write::SubmoduleUpdate {
                recursive: true,
                mode: Some(crate::submodule::ModuleUpdate::Checkout),
                ..Default::default()
            },
            options,
        )?;
    }
    Ok(result)
}

#[derive(Clone, Copy, Debug)]
pub struct CloneOptions<'a> {
    pub bare: bool,
    pub checkout: bool,
    pub no_hardlinks: bool,
    pub depth: Option<NonZeroU32>,
    pub cut: shallow::ShallowCut<'a>,
    pub single_branch: bool,
    pub branch: Option<&'a [u8]>,
    pub filter: Option<&'a [u8]>,
    pub bundle_uri: Option<&'a str>,
    pub ref_format: RefFormat,
    /// Repositories whose object directories the clone borrows through
    /// `objects/info/alternates` (`--reference`, `--reference-if-able`).
    pub references: &'a [CloneReference<'a>],
    /// Copy borrowed objects into the clone and drop its alternates before
    /// the clone becomes visible (`--dissociate`).
    pub dissociate: bool,
}

/// A local repository a clone may borrow objects from.
#[derive(Clone, Copy, Debug)]
pub struct CloneReference<'a> {
    pub path: &'a Path,
    /// `--reference` refuses an unusable repository; `--reference-if-able`
    /// skips it.
    pub required: bool,
}

/// An opened reference repository: its absolute object directory and the
/// commits its refs name, offered to the peer as haves.
struct Borrowed {
    objects: PathBuf,
    tips: BTreeSet<rgit_kernel::oid::Oid>,
}

/// Install alternates only in a private clone, before receiving objects.
fn install_references(
    repo: &Repository,
    borrowed: Vec<Borrowed>,
) -> Result<BTreeSet<rgit_kernel::oid::Oid>, Error> {
    let mut reference_haves = BTreeSet::new();
    if !borrowed.is_empty() {
        // The clone is still private, so the alternates file needs no lock
        // against other writers; it is synced before any object depends on it.
        let mut contents = Vec::new();
        let mut seen = BTreeSet::new();
        for opened in &borrowed {
            // Compare canonical native paths before encoding them for the file.
            if !seen.insert(opened.objects.as_path()) {
                continue;
            }
            contents.extend(crate::store::alternates::quote(
                opened.objects.as_os_str().as_encoded_bytes(),
            ));
            contents.push(b'\n');
            reference_haves.extend(&opened.tips);
        }
        let objects = repo.inner.shared().sub(b"objects")?;
        if objects.mkdir(b"info")? {
            objects.sync_component(crate::fsx::FsyncComponent::Reference)?;
        }
        let mut file = LockFile::acquire_at(
            &objects,
            b"info/alternates",
            crate::fsx::FsyncComponent::Reference,
        )?;
        file.write_all(&contents)?;
        file.commit()?;
    }
    Ok(reference_haves)
}

/// Why a `--reference` repository could not be used, with its cause.
#[derive(Debug)]
struct ReferenceError {
    path: PathBuf,
    source: Error,
}

impl std::fmt::Display for ReferenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "reference repository '{}' is not usable: {}",
            self.path.display(),
            self.source
        )
    }
}

impl std::error::Error for ReferenceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn open_reference(
    reference: &CloneReference<'_>,
    hash: HashKind,
    options: &Options,
) -> Result<Borrowed, Error> {
    open_reference_inner(reference, hash, options).map_err(|source| match source {
        Error::Cancelled => source,
        source => Error::Io(std::io::Error::other(ReferenceError {
            path: reference.path.to_path_buf(),
            source,
        })),
    })
}

fn open_reference_inner(
    reference: &CloneReference<'_>,
    hash: HashKind,
    options: &Options,
) -> Result<Borrowed, Error> {
    let path = options.directory.as_deref().map_or_else(
        || reference.path.to_path_buf(),
        |base| base.join(reference.path),
    );
    let repo = Repository {
        inner: crate::store::Repository::open_transport(&path)?,
    };
    super::quarantine::check_store(&repo)?;
    if repo.object_hash() != hash {
        return Err(Error::Protocol(
            "reference repository object format differs from remote",
        ));
    }
    if !shallow::read(&repo, repo.inner.shared())?.is_empty() {
        return Err(Error::Protocol(
            "cannot use a shallow repository as a reference",
        ));
    }
    borrow_store(&repo, options)
}

fn borrow_store(repo: &Repository, options: &Options) -> Result<Borrowed, Error> {
    let objects = repo.inner.common_dir().join("objects").canonicalize()?;
    let db = repo.inner.local_object_database()?;
    let mut reader = crate::store::odb::ReadSession::new(&db);
    let mut tips = BTreeSet::new();
    let names = repo.inner.reference_names_and_ids()?;
    if names.len() > super::wire::MAX_REFS {
        return Err(Error::Protocol("reference repository exceeds ref limit"));
    }
    let head = repo.inner.head_id()?;
    let mut seen = std::collections::HashSet::with_capacity(names.len() + 1);
    if names.len() >= 64 {
        reader.expect_long_walk();
    }
    for oid in head.into_iter().chain(names.into_iter().map(|r| r.oid)) {
        if !seen.insert(ObjectId::from(oid)) {
            continue;
        }
        options.cancellation.check()?;
        if reader.packed_kind(oid)? == Some(rgit_kernel::oid::ObjectKind::Commit) {
            tips.insert(oid);
            continue;
        }
        let (peeled, object) = reader.peel(oid, None)?;
        if object.kind == rgit_kernel::oid::ObjectKind::Commit {
            tips.insert(peeled);
        }
    }
    Ok(Borrowed { objects, tips })
}

pub fn clone(
    remote: &[u8],
    destination: &Path,
    bare: bool,
    checkout: bool,
    options: &Options,
) -> Result<Repository, Error> {
    clone_with(
        remote,
        destination,
        CloneOptions {
            bare,
            checkout,
            no_hardlinks: false,
            depth: None,
            cut: shallow::ShallowCut::default(),
            single_branch: false,
            branch: None,
            filter: None,
            bundle_uri: None,
            ref_format: RefFormat::Files,
            references: &[],
            dissociate: false,
        },
        options,
    )
}

pub fn clone_with(
    remote: &[u8],
    destination: &Path,
    clone: CloneOptions<'_>,
    options: &Options,
) -> Result<Repository, Error> {
    clone_with_mode(remote, destination, clone, CloneMode::default(), options)
}

/// Explicit overrides for clone defaults inferred from the source and depth.
#[derive(Clone, Copy, Debug, Default)]
pub struct CloneMode<'a> {
    /// Initialize root-only cone mode before checking out files.
    pub sparse: bool,
    pub shared: bool,
    pub origin: Option<&'a [u8]>,
    pub revision: Option<&'a [u8]>,
    pub reject_shallow: Option<bool>,
    pub config: &'a [std::ffi::OsString],
    /// A bare clone mapping all advertised refs to the same local names.
    pub mirror: bool,
    pub local: Option<bool>,
    pub single_branch: Option<bool>,
}

fn clone_config(entries: &[crate::store::config::Entry]) -> Result<Vec<u8>, Error> {
    use write::config::{assignment, header};
    let mut config_append = b"\n".to_vec();
    for entry in entries {
        if let Some(reason) = super::config_refusal(entry) {
            return Err(reason.into());
        }
        match (entry.section.as_ref(), entry.name.as_slice()) {
            (b"core", b"bare" | b"worktree" | b"repositoryformatversion")
            | (b"extensions" | b"include" | b"includeif", _)
            | (b"remote", b"url" | b"pushurl" | b"promisor" | b"partialclonefilter") => {
                return Err(Error::Protocol("unsupported clone configuration"));
            }
            _ => {}
        }
        config_append.extend(header(&entry.section, entry.subsection.as_deref())?);
        config_append.extend_from_slice(b"\n\t");
        config_append.extend(assignment(
            &entry.name,
            entry.value.as_deref().unwrap_or(b"true"),
        )?);
        config_append.push(b'\n');
    }
    Ok(config_append)
}

fn revision_target(announced: &RemoteRefs, name: &[u8]) -> Result<RemoteRef, Error> {
    let short = |prefix: &[u8]| {
        announced
            .refs
            .iter()
            .find(|r| r.name.strip_prefix(prefix) == Some(name) && r.id.is_some())
    };
    if let Some(found) = short(b"")
        .or_else(|| short(b"refs/tags/"))
        .or_else(|| short(b"refs/heads/"))
    {
        return Ok(RemoteRef {
            name: found.name.clone(),
            id: found.id,
            symref_target: None,
            peeled: found.peeled,
        });
    }
    let id = ObjectId::from_hex(name)
        .ok()
        .filter(|id| id.kind() == announced.object_format)
        .ok_or(Error::Protocol("requested clone revision not advertised"))?;
    // A raw want has no corresponding advertised ref name for ref-in-want.
    Ok(RemoteRef {
        name: Vec::new(),
        id: Some(id),
        symref_target: None,
        peeled: None,
    })
}

pub fn clone_with_mode(
    remote: &[u8],
    destination: &Path,
    clone: CloneOptions<'_>,
    mode: CloneMode<'_>,
    options: &Options,
) -> Result<Repository, Error> {
    if mode.sparse && (clone.bare || mode.mirror) {
        return Err(Error::Protocol("sparse checkout requires a worktree"));
    }
    if mode.revision.is_some() && (clone.branch.is_some() || mode.mirror) {
        return Err(Error::Protocol("revision conflicts with branch or mirror"));
    }
    let settings = super::config_stack(None, options)?.unwrap_or_default();
    let extra = mode
        .config
        .iter()
        .map(|pair| crate::store::config_stack::pair(pair.as_encoded_bytes()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut config_append = clone_config(&extra)?;
    let entries = settings.iter().map(|s| &s.entry).chain(&extra);
    let clone_congestion = if options.http_congestion_control.is_none() {
        extra
            .iter()
            .rev()
            .find(|e| {
                e.section.as_ref() == b"rgit"
                    && e.subsection.is_none()
                    && e.name == b"httpcongestioncontrol"
            })
            .map(super::HttpCongestionControl::parse_entry)
            .transpose()?
    } else {
        None
    };
    let fsck = IncomingFsck::resolve(entries.clone())?;
    let _fsync =
        crate::fsx::enter_fsync_policy(crate::fsx::FsyncPolicy::resolve_entries(entries.clone())?);
    let setting = |name: &[u8]| {
        entries
            .clone()
            .rfind(|e| e.section.as_ref() == b"clone" && e.subsection.is_none() && e.name == name)
    };
    let origin = mode
        .origin
        .or_else(|| setting(b"defaultremotename").and_then(|e| e.value.as_deref()))
        .unwrap_or(b"origin");
    let tracking = tracking_prefix(origin)?;
    let reject_shallow = match mode.reject_shallow {
        Some(value) => value,
        None => setting(b"rejectshallow")
            .map(crate::store::config::boolean)
            .transpose()?
            .unwrap_or(false),
    };
    let filter = clone.filter.map(Filter::parse).transpose()?;
    let explicit_bundle = clone.bundle_uri.map(bundle_uri::validate).transpose()?;
    if fsck.is_some() && explicit_bundle.is_some() {
        return Err(Error::Protocol(
            "explicit bundle-uri with incoming fsckObjects is unsupported",
        ));
    }
    let super::Approved {
        url, executable, ..
    } = approve(None, remote, super::SshService::Upload, options)?;
    let depth = depth_request(clone.depth, None, clone.cut, false)?;
    if mode.mirror
        && (!clone.bare
            || clone.branch.is_some()
            || clone.single_branch
            || mode.single_branch == Some(true))
    {
        return Err(Error::Protocol("mirror requires a bare clone of all refs"));
    }
    let single = !mode.mirror
        && mode
            .single_branch
            .unwrap_or(clone.single_branch || depth != Depth::Keep);
    let copy_local_pack = (fsck.is_none()
        && mode.local != Some(false)
        && mode.revision.is_none()
        && !mode.shared
        && depth == Depth::Keep
        && !single
        && filter.is_none()
        && clone.references.is_empty()
        && !clone.dissociate)
        .then_some(if url.starts_with(b"file:") {
            CopyPack::Wanted
        } else {
            CopyPack::Local {
                hardlinks: !clone.no_hardlinks,
            }
        });
    let destination = std::path::absolute(destination)?;
    let parent = destination
        .parent()
        .ok_or(Error::Protocol("clone destination has no parent"))?;
    let leaf = destination
        .file_name()
        .ok_or(Error::Protocol("invalid clone destination"))?;
    let name = leaf.as_encoded_bytes();
    rgit_kernel::path::validate_component(name).map_err(crate::Error::from)?;
    let parent = Anchor::open(parent, Root::Worktree)?;
    if parent.lstat(name)?.is_some() {
        return Err(crate::Error::AlreadyExists(destination).into());
    }

    let mut peer =
        Peer::open_with_congestion(&url, executable, options, None, clone_congestion.as_ref())?;
    let announced = match &peer {
        Peer::Local(source, cancel) => {
            super::local::list_with_peels(source, cancel, super::local::Peels::CloneHints)?
        }
        _ => peer.list_for_fetch(filter.is_some())?,
    };
    if peer.legacy() && depth != Depth::Keep {
        return Err(Error::Protocol("shallow clone requires Git protocol v2"));
    }
    let mut borrowed = Vec::new();
    if let Peer::Local(source, _) = &peer {
        if reject_shallow && !shallow::read(source, source.inner.shared())?.is_empty() {
            return Err(Error::Protocol("source repository is shallow"));
        }
        if mode.shared && mode.local != Some(false) && !url.starts_with(b"file:") {
            borrowed.push(borrow_store(source, options)?);
        }
    }
    let source_objects = if let Peer::Local(source, _) = &peer {
        source
            .inner
            .common_dir()
            .join("objects")
            .canonicalize()
            .ok()
    } else {
        None
    };
    for reference in clone.references {
        let same_as_source =
            if let (Peer::Local(source, _), Some(src_objs)) = (&peer, &source_objects) {
                let ref_path = options.directory.as_deref().map_or_else(
                    || reference.path.to_path_buf(),
                    |base| base.join(reference.path),
                );
                let candidate = [ref_path.join("objects"), ref_path.join(".git/objects")]
                    .into_iter()
                    .find_map(|p| p.canonicalize().ok());
                if candidate.as_deref() == Some(src_objs.as_path())
                    && shallow::read(source, source.inner.shared())?.is_empty()
                {
                    let mut tips = BTreeSet::new();
                    for r in &announced.refs {
                        if let Some(id) = r.peeled.or(r.id) {
                            tips.insert(id.oid());
                        }
                    }
                    borrowed.push(Borrowed {
                        objects: src_objs.clone(),
                        tips,
                    });
                    true
                } else {
                    false
                }
            } else {
                false
            };
        if same_as_source {
            continue;
        }
        match open_reference(reference, announced.object_format, options) {
            Ok(opened) => borrowed.push(opened),
            Err(_) if !reference.required => {}
            Err(error) => return Err(error),
        }
    }
    let bundles = bundle_uri::plan(
        &mut peer,
        explicit_bundle,
        fsck.is_none()
            && match options.bundle_uri {
                Some(enabled) => enabled,
                None => entries
                    .clone()
                    .rfind(|e| {
                        e.section.as_ref() == b"transfer"
                            && e.subsection.is_none()
                            && e.name == b"bundleuri"
                    })
                    .map(crate::store::config::boolean)
                    .transpose()?
                    .unwrap_or(false),
            },
        filter.as_ref(),
    )?;
    if !bundles.is_empty() && depth != Depth::Keep {
        return Err(Error::Protocol("bundle seeding requires complete history"));
    }
    let head = announced
        .refs
        .iter()
        .find(|reference| reference.name == b"HEAD");
    // Bundles and detached sources can omit symref metadata. Git
    // infers a branch only if it points at the advertised HEAD.
    let default_branch = head.and_then(|head| {
        head.symref_target.as_deref().or_else(|| {
            let id = head.id?;
            let preferred = entries
                .clone()
                .rfind(|e| e.section.as_ref() == b"init" && e.name == b"defaultbranch")
                .and_then(|e| e.value.as_deref())
                .unwrap_or(b"master");
            announced
                .refs
                .iter()
                .filter(|r| r.id == Some(id))
                .filter_map(|r| {
                    r.name
                        .strip_prefix(b"refs/heads/")
                        .map(|short| (short, r.name.as_slice()))
                })
                .min_by_key(|(short, _)| (*short != preferred, *short != b"master"))
                .map(|(_, full)| full)
        })
    });
    if let (Some(branch), Some(head)) = (default_branch, head)
        && announced
            .refs
            .iter()
            .find(|reference| reference.name == branch)
            .and_then(|reference| reference.id)
            != head.id
    {
        return Err(Error::Protocol(
            "remote HEAD disagrees with its advertised branch",
        ));
    }
    let revision = mode
        .revision
        .map(|name| revision_target(&announced, name))
        .transpose()?;
    let selected = if let Some(target) = &revision {
        Some(target)
    } else if let Some(name) = clone.branch {
        Some(
            [b"refs/heads/".as_slice(), b"refs/tags/".as_slice()]
                .into_iter()
                .find_map(|prefix| {
                    let full = [prefix, name].concat();
                    announced
                        .refs
                        .iter()
                        .find(|reference| reference.name == full && reference.id.is_some())
                })
                .ok_or(Error::Protocol(
                    "requested clone branch or tag not advertised",
                ))?,
        )
    } else {
        head
    };
    let branch = if mode.revision.is_some() {
        None
    } else if clone.branch.is_some() {
        selected
            .filter(|r| r.name.starts_with(b"refs/heads/"))
            .map(|r| r.name.as_slice())
    } else {
        default_branch
    };
    let initial = branch
        .and_then(|name| name.strip_prefix(b"refs/heads/"))
        .unwrap_or(b"master");
    let mut checkout_id = selected.and_then(|reference| reference.peeled.or(reference.id));

    use write::config::{assignment, header};
    let configured_url = match (&peer, super::local::path(&url)?) {
        (Peer::Local(_, _) | Peer::Bundle(..), Some(path)) if path.is_relative() => {
            let base = options
                .directory
                .clone()
                .map_or_else(std::env::current_dir, Ok)?;
            base.join(path)
                .canonicalize()?
                .as_os_str()
                .as_encoded_bytes()
                .to_vec()
        }
        _ => url,
    };
    let mut extra_fetch = BTreeMap::new();
    for entry in entries.filter(|e| {
        e.section.as_ref() == b"remote"
            && e.subsection.as_deref() == Some(origin)
            && e.name == b"fetch"
    }) {
        let spec = FetchSpec::parse(
            entry.value.as_deref().unwrap_or_default(),
            announced.object_format,
        )?;
        let target = spec
            .target
            .ok_or(Error::Protocol("clone fetch mapping needs a destination"))?;
        for reference in &announced.refs {
            if let Some(id) = reference.id
                && let Some(part) = spec.capture(&reference.name)
            {
                let destination = substitute(target, part);
                validate_refname(&destination).map_err(crate::Error::from)?;
                if extra_fetch
                    .insert(destination, (id, reference))
                    .is_some_and(|(prior, _)| prior != id)
                {
                    return Err(Error::Protocol("conflicting clone fetch mappings"));
                }
                if extra_fetch.len() > super::wire::MAX_REFS {
                    return Err(Error::Protocol("too many clone fetch mappings"));
                }
            }
        }
    }
    config_append.extend(header(b"remote", Some(origin))?);
    config_append.push(b'\n');
    let append = |config: &mut Vec<u8>, name: &[u8], value: &[u8]| -> Result<(), Error> {
        config.push(b'\t');
        config.extend(assignment(name, value)?);
        config.push(b'\n');
        Ok(())
    };
    append(&mut config_append, b"url", &configured_url)?;
    if mode.mirror {
        append(&mut config_append, b"fetch", b"+refs/*:refs/*")?;
        append(&mut config_append, b"mirror", b"true")?;
    } else if !clone.bare && mode.revision.is_none() {
        if !single {
            append(
                &mut config_append,
                b"fetch",
                &[b"+refs/heads/*:", tracking.as_slice(), b"*"].concat(),
            )?;
        } else if let Some(branch) = branch {
            append(
                &mut config_append,
                b"fetch",
                &[b"+", branch, b":", &tracking, initial].concat(),
            )?;
        } else if let Some(tag) = selected.filter(|r| r.name.starts_with(b"refs/tags/")) {
            append(
                &mut config_append,
                b"fetch",
                &[b"+".as_slice(), &tag.name, b":", &tag.name].concat(),
            )?;
        }
        if let Some(branch) = branch {
            config_append.extend(header(b"branch", Some(initial))?);
            config_append.push(b'\n');
            append(&mut config_append, b"remote", origin)?;
            append(&mut config_append, b"merge", branch)?;
        }
    }

    let temporary = PrivateDir::new(&parent, ".rgit-clone-")?;
    let path = temporary.path()?;
    let repo = write::init_with_ref_format(
        &path,
        &InitOptions {
            object_format: match announced.object_format {
                HashKind::Sha1 => ObjectFormat::Sha1,
                HashKind::Sha256 => ObjectFormat::Sha256,
            },
            bare: clone.bare,
            initial_branch: initial.to_vec(),
        },
        clone.ref_format,
    )?;
    let git = repo.inner.git_anchor();
    let (mut config, _) = git.open_read(b"config")?;
    let mut contents = Vec::new();
    config.read_to_end(&mut contents)?;
    drop(config);
    contents.extend_from_slice(&config_append);
    let mut config = LockFile::acquire_at(git, b"config", crate::fsx::FsyncComponent::Reference)?;
    config.write_all(&contents)?;
    config.commit()?;
    // Release the initialized repository's handles before reopening it.
    drop(repo);
    let repo = Repository::discover_history(&path)?;
    let borrows = !borrowed.is_empty();
    let reference_haves = install_references(&repo, borrowed)?;
    let root = preflight(&repo)?;
    let mut haves = bundle_uri::seed(
        &repo,
        &root,
        bundles,
        options,
        Some(origin),
        clone_congestion.as_ref(),
    )?;
    haves.extend(reference_haves);
    let mut refs = Vec::new();
    let mut optional_tags = Vec::new();
    let mut updates = BTreeMap::new();
    let mut set = |name: Vec<u8>, new| {
        updates.insert(
            name.clone(),
            RefEdit {
                name,
                action: RefAction::Set(new),
                expected: RefExpectation::MustNotExist,
            },
        );
    };
    let advertised = if revision.is_some() {
        &[][..]
    } else {
        &announced.refs[..]
    };
    for reference in advertised {
        let Some(new) = reference.id else { continue };
        if mode.mirror && reference.name.starts_with(b"refs/") {
            set(reference.name.clone(), new);
            refs.push(reference);
        } else if let Some(short) = reference.name.strip_prefix(b"refs/heads/") {
            if single && branch != Some(reference.name.as_slice()) {
                continue;
            }
            if !clone.bare {
                set([&tracking[..], short].concat(), new);
            }
            if clone.bare || branch == Some(reference.name.as_slice()) {
                set(reference.name.clone(), new);
            }
            refs.push(reference);
        } else if reference.name.starts_with(b"refs/tags/") {
            if (!single && depth == Depth::Keep)
                || selected.is_some_and(|selected| std::ptr::eq(reference, selected))
            {
                set(reference.name.clone(), new);
                refs.push(reference);
            } else {
                optional_tags.push(reference);
            }
        } else if reference.name == b"HEAD" && clone.branch.is_none() && branch.is_none() {
            refs.push(reference);
        }
    }
    if let Some(reference) = &revision {
        refs.push(reference);
    }
    for (name, (id, reference)) in extra_fetch {
        if let Some(edit) = updates.get(&name) {
            if !matches!(edit.action, RefAction::Set(prior) if prior == id) {
                return Err(Error::Protocol("conflicting clone fetch mappings"));
            }
            continue;
        }
        updates.insert(
            name.clone(),
            RefEdit {
                name,
                action: RefAction::Set(id),
                expected: RefExpectation::MustNotExist,
            },
        );
        refs.push(reference);
    }
    receive(
        &repo,
        &mut peer,
        &root,
        Receive {
            private_clone: true,
            refs,
            optional_tags,
            updates,
            depth,
            update_shallow: !reject_shallow || depth != Depth::Keep,
            filter: filter.as_ref().map(|filter| (filter, origin)),
            haves,
            copy_local_pack,
            log: None,
            fsck: fsck.as_ref(),
        },
    )?;
    let is_bundle = matches!(peer, Peer::Bundle(..));
    // Release network connection pools and transport buffers before repack or checkout.
    drop(peer);
    if (revision.is_some() || is_bundle)
        && let Some(id) = checkout_id
    {
        let db = repo.inner.local_object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        checkout_id = Some(reader.peel(id.oid(), None)?.0.into());
    }
    if !clone.bare
        && mode.revision.is_none()
        && head.is_some_and(|reference| reference.id.is_some())
        && let Some(default) = default_branch
        && (!single || branch == Some(default))
        && let Some(short) = default.strip_prefix(b"refs/heads/")
    {
        let target = [&tracking[..], short].concat();
        repo.edit_symbolic_ref(&[&tracking[..], b"HEAD"].concat(), Some(&target), None)?;
    }
    if branch.is_none()
        && let Some(head) = checkout_id
    {
        let kind = repo.inner.object_database()?.read_one(head.oid())?.kind;
        if kind != rgit_kernel::oid::ObjectKind::Commit {
            return Err(Error::Protocol(
                "clone branch or tag does not name a commit",
            ));
        }
        if let Some(stack) = repo.inner.transport_reftable()? {
            use crate::reftable::{Change, RefValue};
            stack
                .update(
                    &[Change {
                        name: b"HEAD".to_vec(),
                        expected: Some(RefValue::Symbolic(
                            [b"refs/heads/".as_slice(), initial].concat(),
                        )),
                        value: RefValue::Direct(head.as_bytes().to_vec()),
                    }],
                    &[],
                )
                .map_err(|error| crate::Error::Other(Box::new(error)))?;
        } else {
            let mut lock = LockFile::acquire_at(
                repo.inner.git_anchor(),
                b"HEAD",
                crate::fsx::FsyncComponent::Reference,
            )?;
            lock.write_all(format!("{head}\n").as_bytes())?;
            lock.commit()?;
        }
    }
    if borrows && clone.dissociate {
        // Copy every reachable borrowed object, then drop the alternates.
        // Both steps happen inside the private clone directory, so another
        // process sees either no clone or a self-contained one.
        repo.repack(crate::maintenance::RepackOptions {
            all: true,
            delete: true,
            local: false,
            ..Default::default()
        })?;
        write::failpoint("transport.clone-dissociate-before-unlink")?;
        let info = repo.inner.shared().sub(b"objects/info")?;
        info.unlink(b"alternates")?;
        info.sync_component(crate::fsx::FsyncComponent::Reference)?;
    }
    if mode.sparse {
        Repository::discover_history(&path)?
            .sparse_checkout(write::SparseAction::Init(Some(true)))?;
    }
    let _ = (branch, default_branch, head, selected, initial);
    drop(announced);
    if clone.checkout
        && !clone.bare
        && let Some(head) = checkout_id
    {
        // Finish filter processes before publishing or discarding the staging directory.
        let _filters = crate::filter::TemporaryCheckout(repo.git_dir());
        if filter.is_some() {
            promisor::prepare_checkout(
                &Repository::discover_history(&path)?,
                head,
                origin,
                mode.sparse,
                options,
            )?;
        }
        let revision = head.to_string().into_bytes();
        let fresh = Repository::discover_history(&path)?;
        let populated = if mode.sparse {
            false
        } else if matches!(clone.ref_format, RefFormat::Files) {
            // prepare_checkout has materialized the complete tip for
            // filtered clones too. Use the descriptor-bounded fresh checkout.
            LocalRepository::discover(&path)?.checkout_fresh_clone(&fresh, head)?
        } else {
            write::checkout_gitlink_clone(&fresh, head)?
        };
        match clone.ref_format {
            _ if populated => {}
            RefFormat::Files => {
                LocalRepository::discover(&path)?.reset(ResetMode::Hard, &revision)?
            }
            RefFormat::Reftable => Repository::discover_history(&path)?.read_tree(
                write::ReadTreeMode::Reset,
                &[revision],
                true,
            )?,
        }
    }
    options.cancellation.check()?;
    write::failpoint("transport.clone-before-publish")?;
    drop((root, repo));
    temporary.publish(name)?;
    Repository::discover_history(&destination).map_err(Error::from)
}

struct Receive<'a> {
    private_clone: bool,
    refs: Vec<&'a RemoteRef>,
    optional_tags: Vec<&'a RemoteRef>,
    updates: BTreeMap<Vec<u8>, RefEdit>,
    depth: Depth<'a>,
    update_shallow: bool,
    filter: Option<(&'a Filter, &'a [u8])>,
    haves: BTreeSet<rgit_kernel::oid::Oid>,
    copy_local_pack: Option<CopyPack>,
    log: Option<LogPlan<'a>>,
    fsck: Option<&'a IncomingFsck>,
}

#[derive(Clone, Copy)]
enum CopyPack {
    Local { hardlinks: bool },
    Wanted,
}

struct Publication<'a> {
    repo: &'a Repository,
    protect_head: bool,
    private_files: bool,
    cancel: &'a super::Cancellation,
}

impl Publication<'_> {
    // A private clone is published by one final directory rename. Keep
    // ref locks bounded inside it, installing the pack exactly once under
    // the first locks. Never split an existing repository's transaction.
    fn publish(
        &self,
        updates: &[RefEdit],
        log: Option<&write::TransportLog>,
        install: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let Self {
            repo,
            protect_head,
            private_files,
            cancel,
        } = *self;
        // A brand-new private files-backend clone has zero existing refs and no
        // reflogs to append. Write multi-ref initial sets directly into one
        // sorted `packed-refs` file (just as C Git's clone does), avoiding
        // thousands of per-ref openat/mkdir/rename syscalls while preserving
        // ADR-0003 pack-before-refs ordering and failpoints.
        let packed_df_clean = || {
            let names: BTreeSet<&[u8]> = updates.iter().map(|e| e.name.as_slice()).collect();
            names.len() == updates.len()
                && !updates.iter().any(|edit| {
                    let bytes = edit.name.as_slice();
                    bytes
                        .iter()
                        .enumerate()
                        .filter(|&(_, &b)| b == b'/')
                        .any(|(idx, _)| names.contains(&bytes[..idx]))
                })
        };
        if private_files
            && log.is_none()
            && !protect_head
            && updates.len() > 1
            && repo.inner.shared().lstat(b"packed-refs")?.is_none()
            && updates.iter().all(|edit| {
                matches!(edit.action, RefAction::Set(_))
                    && matches!(edit.expected, RefExpectation::MustNotExist)
                    && edit.name.starts_with(b"refs/")
                    && !crate::store::refs::is_per_worktree(&edit.name)
                    && validate_refname(&edit.name).is_ok()
            })
            && packed_df_clean()
        {
            use crate::store::refs::{PACKED_REFS_LIMIT, REF_COUNT_LIMIT};
            if updates.len() <= REF_COUNT_LIMIT {
                let mut bytes = Vec::with_capacity(26 + updates.len().saturating_mul(80));
                bytes.extend_from_slice(b"# pack-refs with: sorted\n");
                let mut fits = true;
                for edit in updates {
                    cancel.check()?;
                    let RefAction::Set(id) = edit.action else {
                        unreachable!();
                    };
                    let hex = id.to_string();
                    if bytes.len() + hex.len() + edit.name.len() + 2 > PACKED_REFS_LIMIT {
                        fits = false;
                        break;
                    }
                    bytes.extend_from_slice(hex.as_bytes());
                    bytes.push(b' ');
                    bytes.extend_from_slice(&edit.name);
                    bytes.push(b'\n');
                }
                if fits {
                    install()?;
                    let mut lock = LockFile::acquire_at(
                        repo.inner.shared(),
                        b"packed-refs",
                        crate::fsx::FsyncComponent::Reference,
                    )?;
                    lock.write_all(&bytes)?;
                    lock.commit()?;
                    return Ok(());
                }
            }
        }
        let limit = (crate::fsx::descriptor_limit() / 4).clamp(1, 256);
        let split = if private_files {
            updates.len().min(limit)
        } else {
            updates.len()
        };
        let (first, rest) = updates.split_at(split);
        repo.publish_transport_refs_logged(first, protect_head, log, install)?;
        for batch in rest.chunks(limit) {
            repo.publish_transport_refs(batch, false, || cancel.check())?;
        }
        Ok(())
    }
}

fn receive(
    repo: &Repository,
    peer: &mut Peer<'_>,
    root: &Anchor,
    mut plan: Receive<'_>,
) -> Result<Vec<FetchChange>, Error> {
    let mut changes = Vec::new();
    let dry_run = plan.log.as_ref().is_some_and(|log| log.dry_run);
    let cancel = peer.cancel();
    let protect_head = plan.log.is_some()
        && plan
            .updates
            .keys()
            .any(|name| name.starts_with(b"refs/heads/"));
    let publication = Publication {
        repo,
        protect_head,
        cancel,
        private_files: plan.private_clone && !repo.inner.format().reftable,
    };
    let common = repo.inner.shared();
    let previous = shallow::read(repo, common)?;
    if let Peer::Bundle(_, header, _) = &*peer {
        if plan.depth != Depth::Keep || !previous.is_empty() || plan.filter.is_some() {
            return Err(Error::Protocol("bundle transfer requires complete history"));
        }
        let db = repo.inner.local_object_database()?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        for id in &header.prerequisites {
            cancel.check()?;
            if reader.read(id.oid())?.kind != rgit_kernel::oid::ObjectKind::Commit {
                return Err(Error::Protocol("bundle prerequisite must be a commit"));
            }
        }
    }
    let destination =
        (!previous.is_empty() || !plan.haves.is_empty() || matches!(peer, Peer::Bundle(..)))
            .then(|| repo.inner.local_object_database())
            .transpose()?;
    let mut available = shallow::Boundaries::new();
    if let Some(db) = &destination {
        let mut reader = crate::store::odb::ReadSession::new(db);
        for &id in &previous {
            match reader.read(id) {
                Ok(object) if object.kind == rgit_kernel::oid::ObjectKind::Commit => {
                    available.insert(id);
                }
                Ok(_) => return Err(Error::Protocol("shallow boundary must name a commit")),
                Err(crate::store::Error::MissingObject(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    if matches!(peer, Peer::Local(..))
        && !previous.is_empty()
        && (available.len() != previous.len() || plan.depth != Depth::Keep)
    {
        plan.haves.clear();
    }
    if plan.depth == Depth::Complete && previous.is_empty() {
        return Err(Error::Protocol("cannot unshallow a complete repository"));
    }
    let mut wants: BTreeSet<_> = plan
        .refs
        .iter()
        .filter_map(|reference| reference.id.map(ObjectId::oid))
        .collect();
    if plan.depth == Depth::Complete {
        peer.unshallow_wants(&mut wants, &available)?;
    }
    let complete = shallow::Boundaries::new();
    let copied = if let (Some(CopyPack::Local { hardlinks }), Peer::Local(source, _)) =
        (plan.copy_local_pack, &*peer)
        && plan.haves.is_empty()
    {
        super::local_clone::transfer(
            source,
            repo,
            root,
            hardlinks,
            Validation {
                required: &plan.refs,
                optional: &[],
                boundaries: &complete,
                previous: &complete,
                destination: None,
                filter: None,
                follow_seed_tags: false,
                common_tips: None,
                wants: &wants,
                ancestry: None,
            },
            cancel,
        )?
    } else {
        false
    };
    // Validate the destination closure before asking a local sender to
    // subtract the same history. A private clone has no published tips,
    // so check every dependency through the installed alternates.
    let reference_clone = plan.log.is_none()
        && matches!(peer, Peer::Local(..))
        && plan.fsck.is_none()
        && destination
            .as_ref()
            .is_some_and(|db| db.alternate_count() != 0)
        && !plan.haves.is_empty();
    if !copied
        && (plan.log.is_some() || reference_clone)
        && plan.depth == Depth::Keep
        && previous.is_empty()
        && plan.filter.is_none()
        && plan.optional_tags.is_empty()
        && !wants.is_empty()
    {
        let opened;
        let db = match &destination {
            Some(db) => db,
            None => {
                opened = repo.inner.local_object_database()?;
                &opened
            }
        };
        let mut reader = crate::store::odb::ReadSession::new(db);
        if let Some(first) = wants.first()
            && reader.contains_local(*first)?
        {
            let validation = Validation {
                required: &plan.refs,
                optional: &[],
                boundaries: &complete,
                previous: &complete,
                destination: Some(db),
                filter: None,
                follow_seed_tags: false,
                // As for an incoming pack, verify the full snapshot
                // of a published have but do not replay its prior history.
                common_tips: (plan.log.is_some()
                    && !plan.haves.is_empty()
                    && matches!(peer, Peer::Local(..))
                    && !promisor::configured(&repo.inner))
                .then_some(&plan.haves),
                wants: &wants,
                ancestry: None,
            };
            let complete = if reference_clone {
                super::quarantine::reference_destination_complete(
                    repo.object_hash(),
                    root,
                    &validation,
                    cancel,
                )?
            } else {
                super::quarantine::destination_complete(repo.object_hash(), &validation, cancel)?
            };
            if complete {
                wants.clear();
            }
        }
    }
    if copied || wants.is_empty() {
        // No fetch will check the discovery session's exit status.
        peer.close()?;
        if let Some((filter, _)) = plan.filter {
            peer.validate_filter(filter)?;
        }
        let log = plan
            .log
            .as_ref()
            .map(|log| -> Result<_, Error> {
                Ok(write::TransportLog {
                    committer: log.committer.clone(),
                    messages: reflog_messages(
                        repo,
                        &plan.updates,
                        &Default::default(),
                        log,
                        &mut changes,
                    )?,
                })
            })
            .transpose()?;
        if dry_run {
            return Ok(changes);
        }
        let updates: Vec<_> = plan.updates.into_values().collect();
        publication.publish(&updates, log.as_ref(), || {
            cancel.check()?;
            if let Some((filter, remote)) = plan.filter {
                promisor::install_config(repo, remote, filter)?;
            }
            if copied {
                write::failpoint("transport.fetch-before-refs")?;
            }
            Ok(())
        })?;
        return Ok(changes);
    }
    let hash = repo.object_hash();
    let ancestry = std::cell::RefCell::new(super::quarantine::Ancestry::new());
    // For a complete, unfiltered local fetch a single physical pack may
    // already be exactly the requested closure. Quarantine proves that
    // every copied object is wanted before installing it.
    let plain_local = plan.log.is_some()
        && plan.depth == Depth::Keep
        && previous.is_empty()
        && plan.filter.is_none()
        && plan.optional_tags.is_empty()
        && plan.fsck.is_none()
        && matches!(peer, Peer::Local(..));
    let copied = if (plain_local || matches!(plan.copy_local_pack, Some(CopyPack::Wanted)))
        && plan.fsck.is_none()
        && plan.haves.is_empty()
        && let Some(input) = peer.complete_pack()?
        && (!plain_local
            || matches!(&*peer, Peer::Local(source, _)
            if source.config_bool("pack.usebitmaps")? == Some(false)
                || crate::store::bitmap::BitmapFiles::open(&source.inner.shared().sub(b"objects")?)?.is_none()))
    {
        copy_pack(
            root,
            input,
            hash,
            Validation {
                required: &plan.refs,
                optional: &[],
                boundaries: &complete,
                previous: &complete,
                destination: None,
                filter: None,
                follow_seed_tags: false,
                common_tips: None,
                wants: &wants,
                ancestry: None,
            },
            plan.fsck,
            cancel,
        )?
    } else {
        None
    };
    let (quarantine, next, pack, followed) = if let Some((quarantine, hash)) = copied {
        (quarantine, complete, hash, Vec::new())
    } else {
        // A delta pruned by local membership omits the children of an
        // object this repository holds without its closure. Retry once
        // with the peer's own selection, which relies on the offered tips.
        let mut prune = true;
        loop {
            let quarantine = Quarantine::new(root)?;
            let mut file = quarantine.create_pack()?;
            let delta = if prune
                && plain_local
                && !plan.haves.is_empty()
                && let Peer::Local(source, _) = &*peer
                && !promisor::configured(&source.inner)
                && shallow::read(source, source.inner.shared())?.is_empty()
            {
                super::push::local_delta(source, repo, &wants, &plan.haves, cancel)?
            } else {
                None
            };
            let pruned = delta.is_some();
            let mut scanned_pack: Option<
                Result<crate::store::pack::ScannedPack, crate::store::Error>,
            > = None;
            let fetched = if let Some(delta) = delta {
                plan.haves.extend(delta.common_commits());
                super::local::FetchedPack {
                    boundaries: shallow::Boundaries::new(),
                    negotiated: None,
                    index: Some(delta.write(&mut file, cancel)?),
                }
            } else if matches!(peer, Peer::Network(..)) {
                let req = FetchRequest {
                    named: &plan.refs,
                    hash,
                    wants: &wants,
                    previous: &available,
                    depth: plan.depth,
                    filter: plan.filter.map(|(filter, _)| filter),
                    haves: &plan.haves,
                };
                let (fetched, scanned) =
                    cancel.finish(crate::store::pack::stream_and_scan_pack(
                        &mut file,
                        hash,
                        || {
                            if cancel.is_cancelled() {
                                Err(std::io::Error::other("Git transport cancelled"))
                            } else {
                                Ok(())
                            }
                        },
                        |sink| peer.fetch(&req, &plan.optional_tags, sink),
                    ))?;
                scanned_pack = Some(scanned);
                fetched
            } else {
                cancel.finish(peer.fetch(
                    &FetchRequest {
                        named: &plan.refs,
                        hash,
                        wants: &wants,
                        previous: &available,
                        depth: plan.depth,
                        filter: plan.filter.map(|(filter, _)| filter),
                        haves: &plan.haves,
                    },
                    &plan.optional_tags,
                    &mut file,
                ))?
            };
            let next = fetched.boundaries;
            if let Some(negotiated) = fetched.negotiated {
                plan.haves = negotiated;
            }
            if plan.depth == Depth::Keep
                && !plan.update_shallow
                && next.iter().any(|id| !previous.contains(id))
            {
                return Err(Error::Protocol(
                    "fetch would introduce shallow boundaries; use --update-shallow",
                ));
            }
            crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
            drop(file);
            write::failpoint("transport.fetch-before-validate")?;
            let shallow_unchanged = available == previous && next == previous;
            let validation = Validation {
                required: &plan.refs,
                optional: &plan.optional_tags,
                boundaries: &next,
                previous: &available,
                destination: destination.as_ref(),
                filter: plan.filter.map(|(filter, _)| filter),
                follow_seed_tags: !plan.haves.is_empty(),
                common_tips: (!plan.haves.is_empty()
                    && plan.log.is_some()
                    && plan.depth == Depth::Keep
                    && shallow_unchanged
                    && plan.filter.is_none()
                    && !promisor::configured(&repo.inner)
                    && matches!(peer, Peer::Network(..) | Peer::Local(..)))
                .then_some(&plan.haves),
                wants: &wants,
                ancestry: plan.log.is_some().then_some(&ancestry),
            };
            let validated = match (fetched.index, scanned_pack) {
                (Some(index), _) => quarantine
                    .validate_indexed_with_fsck(hash, index, validation, cancel, false, plan.fsck)
                    .and_then(|staged| {
                        staged.ok_or(Error::Protocol("locally generated pack was not staged"))
                    }),
                (None, Some(scanned)) => quarantine
                    .validate_scanned_with_fsck(hash, scanned, validation, cancel, plan.fsck),
                (None, None) => quarantine.validate_with_fsck(hash, validation, cancel, plan.fsck),
            };
            match cancel.finish(validated) {
                // A reference clone can have the advertised commit but
                // lack a descendant. Retry from the complete local source
                // without promising any alternate closure to the sender.
                Err(error)
                    if reference_clone
                        && !plan.haves.is_empty()
                        && super::quarantine::missing_dependency(&error) =>
                {
                    plan.haves.clear();
                    prune = false;
                    *ancestry.borrow_mut() = super::quarantine::Ancestry::new();
                }
                Err(error) if pruned && super::quarantine::missing_dependency(&error) => {
                    prune = false;
                    *ancestry.borrow_mut() = super::quarantine::Ancestry::new();
                }
                validated => {
                    let (pack, followed) = validated?;
                    break (quarantine, next, pack, followed);
                }
            }
        }
    };
    for reference in followed {
        if let Some(id) = reference.id {
            plan.updates
                .insert(reference.name.clone(), tag_edit(reference, id));
        }
    }
    let expanded: shallow::Boundaries = previous.union(&next).copied().collect();
    let introduction = expanded != previous;
    let first = if introduction { &expanded } else { &next };
    let log = plan
        .log
        .as_ref()
        .map(|log| -> Result<_, Error> {
            Ok(write::TransportLog {
                committer: log.committer.clone(),
                messages: reflog_messages(
                    repo,
                    &plan.updates,
                    &ancestry.borrow(),
                    log,
                    &mut changes,
                )?,
            })
        })
        .transpose()?;
    if dry_run {
        return Ok(changes);
    }
    let staged = shallow::Change::stage(repo, common, &previous, first)?;
    let updates: Vec<_> = plan.updates.into_values().collect();
    publication.publish(&updates, log.as_ref(), || {
        cancel.check()?;
        if let Some((filter, remote)) = plan.filter {
            promisor::install_config(repo, remote, filter)?;
        }
        if introduction {
            // A boundary may safely name an unreferenced object before its
            // pack index becomes visible. Once the index is visible, every
            // shallow object in it already has a boundary.
            quarantine.install_with(pack, plan.filter.is_some(), || {
                staged.publish()?;
                write::failpoint("transport.shallow-after-additions")?;
                Ok(())
            })?;
            write::failpoint("transport.shallow-after-index")?;
            if expanded != next {
                shallow::Change::stage(repo, common, &expanded, &next)?.publish()?;
            }
        } else {
            quarantine.install_with(pack, plan.filter.is_some(), || Ok(()))?;
            write::failpoint("transport.shallow-after-index")?;
            // Keep the previous cut until its missing ancestry is indexed.
            staged.publish()?;
        }
        write::failpoint("transport.fetch-before-refs")?;
        Ok(())
    })?;
    Ok(changes)
}

fn copy_pack<'a>(
    root: &'a Anchor,
    (input, index): (std::fs::File, Vec<u8>),
    hash: HashKind,
    validation: Validation<'_, '_>,
    fsck: Option<&IncomingFsck>,
    cancel: &super::Cancellation,
) -> Result<Option<(Quarantine<'a>, rgit_kernel::oid::Oid)>, Error> {
    let quarantine = Quarantine::new(root)?;
    let mut file = quarantine.create_pack()?;
    let mut reader = input.take(super::wire::MAX_STREAM_PACK + 1);
    let mut buffer = vec![0; 64 * 1024];
    loop {
        cancel.check()?;
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        if reader.limit() == 0 {
            return Err(Error::Protocol("local pack copy exceeds size limit"));
        }
        file.write_all(&buffer[..count])?;
    }
    crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
    drop(file);
    let copied = cancel.finish(
        quarantine.validate_indexed_with_fsck(hash, index, validation, cancel, true, fsck),
    )?;
    Ok(copied.map(|(id, _)| (quarantine, id)))
}

pub(super) fn tracking_prefix(remote: &[u8]) -> Result<Vec<u8>, Error> {
    let prefix = [b"refs/remotes/", remote, b"/"].concat();
    validate_refname(&[&prefix[..], b"HEAD"].concat()).map_err(crate::Error::from)?;
    Ok(prefix)
}

pub(super) fn local_refs(repo: &Repository) -> Result<BTreeMap<Vec<u8>, ObjectId>, Error> {
    Ok(repo
        .inner
        .transport_references()?
        .into_iter()
        .map(|reference| (reference.name, reference.oid.into()))
        .collect())
}

pub(super) fn expectation(old: Option<ObjectId>) -> RefExpectation {
    old.map_or(RefExpectation::MustNotExist, RefExpectation::MustEqual)
}

pub(super) fn tag_differences(
    local: &BTreeMap<Vec<u8>, ObjectId>,
    remote: &[RemoteRef],
) -> Vec<TagDifference> {
    let remote: BTreeMap<_, _> = remote
        .iter()
        .filter(|r| r.name.starts_with(b"refs/tags/"))
        .filter_map(|r| r.id.map(|id| (r.name.as_slice(), id)))
        .collect();
    let names: BTreeSet<_> = local
        .keys()
        .map(Vec::as_slice)
        .filter(|name| name.starts_with(b"refs/tags/"))
        .chain(remote.keys().copied())
        .collect();
    names
        .into_iter()
        .filter_map(|name| {
            let local = local.get(name).copied();
            let remote = remote.get(name).copied();
            (local != remote).then(|| TagDifference {
                name: name.to_vec(),
                local,
                remote,
            })
        })
        .collect()
}

// A submodule's two destination roots are already held by its transaction.
/// What a submodule clone or fetch selects from its remote.
#[derive(Clone, Copy, Default)]
pub(crate) struct ModuleSelection<'a> {
    pub(crate) branch: Option<&'a [u8]>,
    pub(crate) target: Option<ObjectId>,
    pub(crate) depth: Option<NonZeroU32>,
    pub(crate) reference: Option<&'a Path>,
    pub(crate) dissociate: bool,
}

pub(crate) fn clone_submodule(
    parent: &Repository,
    git: Anchor,
    worktree: Anchor,
    url: &[u8],
    selection: ModuleSelection<'_>,
    options: &Options,
) -> Result<(Repository, ObjectId), Error> {
    let ModuleSelection {
        branch,
        target,
        depth,
        ..
    } = selection;
    let super::Approved {
        url: approved,
        executable,
        ..
    } = super::approve_submodule_clone(parent, url, options)?;
    let mut peer = Peer::open(&approved, executable, options, Some(parent))?;
    let refs = peer.list()?;
    if refs.object_format != parent.object_hash() {
        return Err(Error::Protocol(
            "submodule object format differs from superproject",
        ));
    }
    let reference = selection
        .reference
        .map(|path| {
            open_reference(
                &CloneReference {
                    path,
                    required: true,
                },
                refs.object_format,
                options,
            )
        })
        .transpose()?;
    let selected = submodule_tip(&refs, branch)?;
    let initial = selected
        .symref_target
        .as_deref()
        .unwrap_or(&selected.name)
        .strip_prefix(b"refs/heads/")
        .unwrap_or(b"master");
    let tip = selected
        .id
        .ok_or(Error::Protocol("submodule remote HEAD is unborn"))?;
    write::init::initialize_submodule(
        &git,
        refs.object_format,
        parent.inner.format().reftable,
        initial,
    )?;
    let repo = Repository {
        inner: crate::store::Repository::open_submodule(git, worktree)?,
    };
    // A dissociated module may check out an unadvertised gitlink. Fetch
    // its complete closure directly, including objects outside advertised refs.
    let haves = if selection.dissociate {
        BTreeSet::new()
    } else {
        install_references(&repo, reference.into_iter().collect())?
    };
    let mut updates = BTreeMap::new();
    let mut required = Vec::new();
    for reference in &refs.refs {
        let Some(id) = reference.id else { continue };
        // A shallow module clone follows only the selected branch, like
        // `clone --depth`, which implies a single branch.
        if depth.is_some()
            && reference.name != selected.name
            && reference.name.as_slice() != selected.symref_target.as_deref().unwrap_or_default()
        {
            continue;
        }
        if let Some(short) = reference.name.strip_prefix(b"refs/heads/") {
            let name = [b"refs/remotes/origin/", short].concat();
            updates.insert(
                name.clone(),
                RefEdit {
                    name,
                    action: RefAction::Set(id),
                    expected: RefExpectation::MustNotExist,
                },
            );
            if short == initial {
                let name = reference.name.clone();
                updates.insert(
                    name.clone(),
                    RefEdit {
                        name,
                        action: RefAction::Set(id),
                        expected: RefExpectation::MustNotExist,
                    },
                );
            }
        } else if reference.name.starts_with(b"refs/tags/") {
            updates.insert(reference.name.clone(), tag_edit(reference, id));
        } else if reference.name != b"HEAD" {
            continue;
        }
        required.push(reference);
    }
    let direct = target.map(|id| RemoteRef {
        name: b"HEAD".to_vec(),
        id: Some(id),
        symref_target: None,
        peeled: None,
    });
    if let Some(direct) = &direct {
        required.push(direct);
    }
    let fsck = resolve_incoming_fsck(Some(parent), options)?;
    let root = preflight(&repo)?;
    receive(
        &repo,
        &mut peer,
        &root,
        Receive {
            private_clone: false,
            refs: required,
            optional_tags: Vec::new(),
            updates,
            depth: depth.map_or(Depth::Keep, Depth::Limit),
            update_shallow: true,
            filter: None,
            haves,
            copy_local_pack: None,
            log: None,
            fsck: fsck.as_ref(),
        },
    )?;
    if let Some(default) = refs
        .refs
        .iter()
        .find(|reference| reference.name == b"HEAD")
        .and_then(|reference| reference.symref_target.as_deref())
        .and_then(|reference| reference.strip_prefix(b"refs/heads/"))
    {
        repo.edit_symbolic_ref(
            b"refs/remotes/origin/HEAD",
            Some(&[b"refs/remotes/origin/", default].concat()),
            None,
        )?;
    }
    Ok((repo, target.unwrap_or(tip)))
}

pub(crate) fn fetch_submodule(
    repo: &Repository,
    selection: ModuleSelection<'_>,
    options: &Options,
) -> Result<ObjectId, Error> {
    let ModuleSelection {
        branch,
        target,
        depth,
        ..
    } = selection;
    let super::Approved {
        url,
        executable,
        named,
    } = approve(
        Some(repo),
        repo.default_module_remote()?,
        super::SshService::Upload,
        options,
    )?;
    if named.is_none() {
        return Err(Error::Protocol("submodule remote is missing"));
    }
    super::submodule_protocol(repo, &url, options)?;
    let mut peer = Peer::open(&url, executable, options, Some(repo))?;
    let announced = peer.list()?;
    if announced.object_format != repo.object_hash() {
        return Err(Error::Protocol("submodule remote changed object format"));
    }
    let direct;
    let selected = if let Some(id) = target {
        direct = RemoteRef {
            name: b"HEAD".to_vec(),
            id: Some(id),
            symref_target: None,
            peeled: None,
        };
        &direct
    } else {
        submodule_tip(&announced, branch)?
    };
    let tip = selected
        .id
        .ok_or(Error::Protocol("submodule remote HEAD is unborn"))?;
    let mut updates = BTreeMap::new();
    if target.is_none()
        && let Some(short) = selected
            .symref_target
            .as_deref()
            .unwrap_or(&selected.name)
            .strip_prefix(b"refs/heads/")
    {
        let name = [b"refs/remotes/", repo.default_module_remote()?, b"/", short].concat();
        let expected = expectation(local_refs(repo)?.get(&name).copied());
        updates.insert(
            name.clone(),
            RefEdit {
                name,
                action: RefAction::Set(tip),
                expected,
            },
        );
    }
    let fsck = resolve_incoming_fsck(Some(repo), options)?;
    let root = preflight(repo)?;
    receive(
        repo,
        &mut peer,
        &root,
        Receive {
            private_clone: false,
            refs: vec![selected],
            optional_tags: Vec::new(),
            updates,
            depth: depth.map_or(Depth::Keep, Depth::Limit),
            update_shallow: true,
            filter: None,
            haves: BTreeSet::new(),
            copy_local_pack: None,
            log: None,
            fsck: fsck.as_ref(),
        },
    )?;
    Ok(tip)
}

fn submodule_tip<'a>(refs: &'a RemoteRefs, branch: Option<&[u8]>) -> Result<&'a RemoteRef, Error> {
    let name = branch.map_or_else(
        || b"HEAD".to_vec(),
        |short| [b"refs/heads/", short].concat(),
    );
    refs.refs
        .iter()
        .find(|reference| reference.name == name)
        .ok_or(Error::Protocol(
            "requested submodule branch was not advertised",
        ))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::write::{self, CommitRequest, InitOptions, Signature};

    fn sig(sec: i64) -> Signature {
        Signature {
            name: b"TransferTest".to_vec(),
            email: b"transfer@example.invalid".to_vec(),
            seconds: sec,
            offset_minutes: 0,
        }
    }

    #[test]
    fn fetch_spec_parsing_wildcards_and_exclusions() -> Result<(), Box<dyn std::error::Error>> {
        let wild = FetchSpec::parse(b"+refs/heads/*:refs/remotes/origin/*", HashKind::Sha1)?;
        assert!(wild.force && !wild.negative);
        assert_eq!(
            wild.capture(b"refs/heads/feat/x"),
            Some(b"feat/x".as_slice())
        );
        assert_eq!(wild.capture(b"refs/tags/v1"), None);
        assert_eq!(
            substitute(wild.target.ok_or("target")?, b"feat/x"),
            b"refs/remotes/origin/feat/x"
        );

        let neg = FetchSpec::parse(b"^refs/heads/wip/*", HashKind::Sha1)?;
        assert!(neg.negative && !neg.force && neg.target.is_none());
        assert_eq!(neg.capture(b"refs/heads/wip/a"), Some(b"a".as_slice()));

        // Negative refspec with destination or raw OID must fail.
        assert!(FetchSpec::parse(b"^refs/heads/a:refs/remotes/o/a", HashKind::Sha1).is_err());
        assert!(
            FetchSpec::parse(
                &[b"^".as_slice(), b"1".repeat(40).as_slice()].concat(),
                HashKind::Sha1
            )
            .is_err()
        );
        // Mismatched wildcard between source and target must fail.
        assert!(
            FetchSpec::parse(b"refs/heads/*:refs/remotes/origin/main", HashKind::Sha1).is_err()
        );
        // Empty source or invalid destination namespace must fail.
        assert!(FetchSpec::parse(b":refs/remotes/origin/main", HashKind::Sha1).is_err());
        assert!(FetchSpec::parse(b"refs/heads/main:refs/evil/main", HashKind::Sha1).is_err());
        Ok(())
    }

    #[test]
    fn depth_request_validates_conflicts_bounds_and_cuts() -> Result<(), Box<dyn std::error::Error>>
    {
        let five = NonZeroU32::new(5).ok_or("5")?;
        let two = NonZeroU32::new(2).ok_or("2")?;
        assert_eq!(
            depth_request(Some(five), None, shallow::ShallowCut::default(), false)?,
            Depth::Limit(five)
        );
        assert_eq!(
            depth_request(None, Some(two), shallow::ShallowCut::default(), false)?,
            Depth::Relative(two)
        );
        assert_eq!(
            depth_request(None, None, shallow::ShallowCut::default(), true)?,
            Depth::Complete
        );
        // Conflicting shallow options rejected.
        assert!(
            depth_request(
                NonZeroU32::new(1),
                NonZeroU32::new(1),
                shallow::ShallowCut::default(),
                false
            )
            .is_err()
        );
        assert!(
            depth_request(
                NonZeroU32::new(1),
                None,
                shallow::ShallowCut::default(),
                true
            )
            .is_err()
        );
        // Out-of-range finite depth rejected.
        assert!(
            depth_request(
                NonZeroU32::new(i32::MAX as u32),
                None,
                shallow::ShallowCut::default(),
                false
            )
            .is_err()
        );
        // Negative timestamp or invalid exclude revision rejected.
        assert!(
            depth_request(
                None,
                None,
                shallow::ShallowCut {
                    since: Some(-1),
                    exclude: &[]
                },
                false
            )
            .is_err()
        );
        assert!(
            depth_request(
                None,
                None,
                shallow::ShallowCut {
                    since: None,
                    exclude: &[b""]
                },
                false
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn fetch_head_formatting_and_url_normalization() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            fetch_head_url(b"https://example.invalid/repo.git/"),
            b"https://example.invalid/repo"
        );
        assert_eq!(fetch_head_url(b"/tmp/foo.git///"), b"/tmp/foo");
        assert_eq!(fetch_head_url(b"/"), b"/");

        let oid = ObjectId::from_hex(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")?;
        let formatted = format_fetch_head(
            &[
                FetchHeadEntry {
                    id: oid,
                    name: b"refs/heads/main".to_vec(),
                    for_merge: true,
                },
                FetchHeadEntry {
                    id: oid,
                    name: b"refs/tags/v1".to_vec(),
                    for_merge: false,
                },
                FetchHeadEntry {
                    id: oid,
                    name: b"HEAD".to_vec(),
                    for_merge: true,
                },
            ],
            b"https://example.invalid/org/repo.git/",
        );
        let text = String::from_utf8(formatted)?;
        assert_eq!(
            text,
            format!(
                "{oid}\t\tbranch 'main' of https://example.invalid/org/repo\n\
                 {oid}\tnot-for-merge\ttag 'v1' of https://example.invalid/org/repo\n\
                 {oid}\t\thttps://example.invalid/org/repo\n"
            )
        );
        Ok(())
    }

    #[test]
    fn clone_config_refuses_unsafe_overrides_and_tracking_spec_prune_logic()
    -> Result<(), Box<dyn std::error::Error>> {
        let pair = |raw: &[u8]| crate::store::config_stack::pair(raw);
        assert!(clone_config(&[pair(b"user.name=Alice")?]).is_ok());
        for bad in [
            b"core.bare=true".as_slice(),
            b"extensions.objectformat=sha256",
            b"remote.origin.url=https://evil.invalid/r",
            b"core.sshCommand=sh -c evil",
        ] {
            assert!(
                clone_config(&[pair(bad)?]).is_err(),
                "{:?} should be refused",
                bad.escape_ascii()
            );
        }

        let oid1 = ObjectId::from_hex(b"1111111111111111111111111111111111111111")?;
        let oid2 = ObjectId::from_hex(b"2222222222222222222222222222222222222222")?;
        let local = BTreeMap::from([
            (b"refs/remotes/origin/keep".to_vec(), oid1),
            (b"refs/remotes/origin/stale".to_vec(), oid2),
            (b"refs/remotes/origin/HEAD".to_vec(), oid1),
        ]);
        let announced = RemoteRefs {
            object_format: HashKind::Sha1,
            refs: vec![RemoteRef {
                name: b"refs/heads/keep".to_vec(),
                id: Some(oid1),
                symref_target: None,
                peeled: None,
            }],
        };
        let specs = [TrackingSpec {
            source: b"refs/heads/*",
            target: b"refs/remotes/origin/*",
            excluded: std::sync::Arc::from([]),
        }];
        let mut edits = BTreeMap::new();
        plan_prune(&local, &announced, &specs, &mut edits, false);
        assert_eq!(edits.len(), 1);
        assert!(edits.contains_key(b"refs/remotes/origin/stale".as_slice()));
        assert!(matches!(
            edits[b"refs/remotes/origin/stale".as_slice()].action,
            RefAction::Delete
        ));
        Ok(())
    }

    #[test]
    fn local_clone_fetch_and_prune_roundtrip_with_ancestry_checks()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let work = write::init(&src, &InitOptions::default())?;
        fs::write(src.join("a.txt"), b"v1\n")?;
        work.add(&[crate::BStr::new(b"a.txt")])?;
        let c1 = work
            .commit(&CommitRequest {
                message: b"c1\n".to_vec(),
                author: sig(1_700_000_000),
                committer: sig(1_700_000_000),
                allow_empty: false,
            })?
            .id;

        let dst = dir.path().join("dst");
        clone(
            src.as_os_str().as_encoded_bytes(),
            &dst,
            false,
            true,
            &Options::default(),
        )?;

        // Advance source with a second commit and fetch incrementally.
        fs::write(src.join("a.txt"), b"v2\n")?;
        work.add(&[crate::BStr::new(b"a.txt")])?;
        let c2 = work
            .commit(&CommitRequest {
                message: b"c2\n".to_vec(),
                author: sig(1_700_000_100),
                committer: sig(1_700_000_100),
                allow_empty: false,
            })?
            .id;

        let dst_repo = super::super::TransportRepository::discover(&dst)?;
        let outcome = fetch(&dst_repo, b"origin", &Options::default())?;
        assert!(
            outcome
                .updated
                .iter()
                .any(|r| r == b"refs/remotes/origin/master")
        );
        assert!(outcome.changes.iter().any(|c| {
            c.name == b"refs/remotes/origin/master"
                && c.old == c1
                && c.new == c2
                && matches!(c.kind, FetchChangeKind::FastForward)
        }));
        let db = dst_repo.0.inner.local_object_database()?;
        assert!(descends(&db, &Default::default(), c1.oid(), c2.oid())?);
        assert!(!descends(&db, &Default::default(), c2.oid(), c1.oid())?);
        Ok(())
    }
}
