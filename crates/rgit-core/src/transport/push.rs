use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
};

use rgit_kernel::{
    oid::{ObjectKind, Oid},
    refname::validate_refname,
};

use crate::{
    BStr, GraphLimits, ObjectId, Repository,
    store::{
        loose::checksum,
        odb::ReadSession,
        pack::write::{HEADER, PackWriter},
    },
    write::{RefAction, RefEdit, TransportLog, failpoint},
};

use super::{
    Cancellation, Error, Options, RemoteRef, TagDifference, approve, check_hooks,
    local::{self, Peer, scoped_links},
    quarantine::{Quarantine, Validation, preflight},
    shallow::{self, Boundaries},
    transfer::{expectation, local_refs, tag_differences, tracking_specs},
    wire::{self, Acknowledgments, ReceiveAdvertisement, ReceiveUpdate},
};

#[derive(Clone, Copy, Debug)]
pub struct PushRef<'a> {
    pub source: &'a [u8],
    pub destination: &'a [u8],
    /// A leading `+` on the refspec: allow a non-fast-forward update of
    /// this destination only, as `--force` does for every destination.
    pub force: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Lease<'a> {
    Tracking,
    Ref {
        name: &'a [u8],
        expected: Option<&'a [u8]>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PushSubmodules {
    #[default]
    No,
    Check,
    OnDemand,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PushOptions<'a> {
    pub all: bool,
    pub mirror: bool,
    pub set_upstream: bool,
    pub send_pack: bool,
    pub force_if_includes: Option<bool>,
    pub signed: Option<&'a str>,
    pub recurse: PushSubmodules,
    pub force: bool,
    pub tags: bool,
    pub leases: &'a [Lease<'a>],
    /// Update every ref or none (`--atomic`). A local rejection sends no
    /// commands, and the receiver must advertise the `atomic` capability.
    pub atomic: bool,
    pub dry_run: bool,
    /// Collect source names and abbreviated update ranges for reporting.
    pub porcelain: bool,
}

/// The reason reported for refs withheld because another ref of an atomic
/// push was rejected.
pub const ATOMIC_PUSH_FAILED: &[u8] = b"atomic push failed";

#[derive(Debug, PartialEq, Eq)]
pub enum PushStatus {
    UpToDate,
    Accepted,
    Rejected(Vec<u8>),
    Unacknowledged,
}

#[derive(Debug)]
pub struct PushReport {
    pub source: Vec<u8>,
    pub destination: Vec<u8>,
    pub old: Option<String>,
    pub new: Option<String>,
    pub forced: bool,
    pub remote_rejection: bool,
}

#[derive(Debug)]
pub struct PushOutcome {
    pub url: Vec<u8>,
    pub reports: Vec<PushReport>,
    pub refs: BTreeMap<Vec<u8>, PushStatus>,
    pub tags: Vec<TagDifference>,
    pub tracking_error: Option<Error>,
    /// Subsequent push URLs in configuration order. Each has its own status.
    pub additional: Vec<PushOutcome>,
}

pub fn push(
    repo: &super::TransportRepository,
    remote: &[u8],
    refspecs: &[PushRef<'_>],
    options: &Options,
) -> Result<PushOutcome, Error> {
    push_with(
        repo,
        Some(remote),
        refspecs,
        PushOptions::default(),
        options,
    )
}

/// Resolve a group to configured remote names only. A misspelled member
/// must never turn into an implicit filesystem destination.
pub fn push_group(
    repo: &super::TransportRepository,
    name: &[u8],
    options: &Options,
) -> Result<Vec<Vec<u8>>, Error> {
    let stack = super::config_stack(Some(&repo.0), options)?;
    let entries: Vec<_> = match &stack {
        Some(stack) => stack.iter().map(|s| &s.entry).collect(),
        None => super::configuration(&repo.0).collect(),
    };
    let members = super::remote::group_members(&entries, name)?;
    for member in &members {
        if approve(Some(&repo.0), member, super::SshService::Receive, options)?
            .named
            .is_none()
        {
            return Err(Error::Protocol("unknown push group member"));
        }
    }
    Ok(members)
}

pub fn push_with(
    repo: &super::TransportRepository,
    remote: Option<&[u8]>,
    refspecs: &[PushRef<'_>],
    push: PushOptions<'_>,
    options: &Options,
) -> Result<PushOutcome, Error> {
    let _fsync = repo.0.enter_fsync_policy()?;
    crate::without_replace_objects(|| push_raw(repo, remote, refspecs, push, options, 0))
}

struct PushConfig<'a> {
    entries: &'a [&'a crate::store::config::Entry],
    branch: Option<Vec<u8>>,
}

impl<'a> PushConfig<'a> {
    fn short_branch(&self) -> Option<&[u8]> {
        self.branch.as_deref()?.strip_prefix(b"refs/heads/")
    }

    fn setting(
        &self,
        section: &[u8],
        subsection: Option<&[u8]>,
        key: &[u8],
    ) -> Option<&'a crate::store::config::Entry> {
        self.entries.iter().copied().rfind(|e| {
            e.section.as_ref() == section && e.subsection.as_deref() == subsection && e.name == key
        })
    }

    fn value(&self, section: &[u8], subsection: Option<&[u8]>, key: &[u8]) -> Option<&'a [u8]> {
        self.setting(section, subsection, key)?.value.as_deref()
    }

    fn default_remote(&self) -> &[u8] {
        let short = self.short_branch();
        short
            .and_then(|name| self.value(b"branch", Some(name), b"pushremote"))
            .or_else(|| self.value(b"remote", None, b"pushdefault"))
            .or_else(|| short.and_then(|name| self.value(b"branch", Some(name), b"remote")))
            .unwrap_or(b"origin")
    }
}

fn push_raw(
    repo: &super::TransportRepository,
    remote: Option<&[u8]>,
    refspecs: &[PushRef<'_>],
    push: PushOptions<'_>,
    options: &Options,
    depth: usize,
) -> Result<PushOutcome, Error> {
    let repo = &repo.0;
    if depth > 64 {
        return Err(Error::Protocol("submodule recursion limit"));
    }
    let (branch, _) = repo.inner.head_reference()?;
    let stack = super::config_stack(Some(repo), options)?;
    let entries: Vec<_> = match &stack {
        Some(stack) => stack.iter().map(|s| &s.entry).collect(),
        None => super::configuration(repo).collect(),
    };
    let config = PushConfig {
        entries: &entries,
        branch,
    };
    let remote = remote.unwrap_or_else(|| config.default_remote());
    let destinations = super::approve_all(Some(repo), remote, super::SshService::Receive, options)?;
    if destinations.len() > 1 && (push.atomic || push.send_pack) {
        return Err(Error::Protocol(
            "atomic push and send-pack require a single destination",
        ));
    }
    if depth != 0 {
        for destination in &destinations {
            if destination.named.is_none() {
                return Err(Error::Protocol("submodule remote is missing"));
            }
            super::submodule_protocol(repo, &destination.url, options)?;
        }
    }
    let mut results = destinations.into_iter().map(|destination| {
        push_one(
            repo,
            remote,
            refspecs,
            push,
            options,
            depth,
            destination,
            &config,
        )
    });
    let mut first = results
        .next()
        .ok_or(Error::Protocol("missing push URL"))??;
    first.additional = results.collect::<Result<_, _>>()?;
    Ok(first)
}

#[allow(clippy::too_many_arguments)]
fn push_one(
    repo: &Repository,
    remote: &[u8],
    refspecs: &[PushRef<'_>],
    push: PushOptions<'_>,
    options: &Options,
    depth: usize,
    destination_info: super::Approved,
    settings: &PushConfig<'_>,
) -> Result<PushOutcome, Error> {
    let branch = &settings.branch;
    let short = settings.short_branch();
    let entries = settings.entries;
    // Explicit push options replace the configured list. An empty config
    // value clears earlier entries, including those from lower scopes.
    let mut configured_options = Vec::new();
    if !push.send_pack && options.server_options.is_empty() {
        for entry in entries.iter().filter(|e| {
            e.section.as_ref() == b"push" && e.subsection.is_none() && e.name == b"pushoption"
        }) {
            let value = entry
                .value
                .as_deref()
                .ok_or(Error::Protocol("push.pushOption requires a value"))?;
            if value.is_empty() {
                configured_options.clear();
            } else {
                configured_options.push(value.to_vec());
            }
        }
        super::validate_server_options(&configured_options)?;
    }
    let push_options = if options.server_options.is_empty() {
        &configured_options
    } else {
        &options.server_options
    };
    let includes = match push.force_if_includes {
        Some(value) => value,
        None => settings
            .setting(b"push", None, b"useforceifincludes")
            .map(crate::store::config::boolean)
            .transpose()?
            .unwrap_or(false),
    };
    let signing = push
        .signed
        .map(str::as_bytes)
        .or_else(|| settings.value(b"push", None, b"gpgsign"))
        .unwrap_or(b"false");
    let if_asked = signing.eq_ignore_ascii_case(b"if-asked");
    if !if_asked
        && ![b"false".as_slice(), b"no", b"off", b"0"]
            .iter()
            .any(|v| signing.eq_ignore_ascii_case(v))
    {
        return Err(rgit_kernel::transport::Refusal::Signing.into());
    }
    let mirror = push.mirror
        || (!push.send_pack
            && depth == 0
            && settings
                .setting(b"remote", Some(remote), b"mirror")
                .map(crate::store::config::boolean)
                .transpose()?
                .unwrap_or(false));
    if mirror && (push.all || push.tags || !refspecs.is_empty() || push.send_pack) {
        return Err(Error::Protocol(
            "mirror conflicts with explicit push selections",
        ));
    }
    let remote_name = remote;
    let super::Approved {
        url,
        executable,
        named,
    } = destination_info;
    super::quarantine::check_store(repo)?;
    let tracking = named
        .as_deref()
        // A mirror clone maps every ref to itself. A regular repository
        // using --mirror still updates its usual remote-tracking branches.
        .filter(|name| {
            !(mirror && settings.value(b"remote", Some(name), b"fetch") == Some(b"+refs/*:refs/*"))
        })
        .map(|name| tracking_specs(repo, name))
        .transpose()?
        .unwrap_or_default();
    let common = repo.inner.shared();
    let boundaries = shallow::read(repo, common)?;
    let local = local_refs(repo)?;
    let null = ObjectId::null(repo.object_hash());
    let mut specs = BTreeMap::new();
    let mut forced = BTreeSet::new();
    let mut order = Vec::new();
    let mut push_sources = BTreeMap::new();
    let mut deletions = BTreeSet::new();
    let db = repo.inner.object_database()?;
    let mut reader = ReadSession::new(&db);
    let mut mappings = refspecs.to_vec();
    if mappings.is_empty()
        && !mirror
        && !push.all
        && !push.tags
        && !push.send_pack
        && let Some(name) = named.as_deref()
    {
        for entry in entries.iter().filter(|e| {
            e.section.as_ref() == b"remote"
                && e.subsection.as_deref() == Some(name)
                && e.name == b"push"
        }) {
            let raw = entry.value.as_deref().unwrap_or_default();
            let force = raw.starts_with(b"+");
            let mut fields = raw
                .strip_prefix(b"+")
                .unwrap_or(raw)
                .splitn(2, |&b| b == b':');
            let source = fields.next().unwrap_or_default();
            let destination = fields.next().unwrap_or(source);
            if source.is_empty() && destination.is_empty() {
                return Err(Error::Protocol("invalid configured push mapping"));
            }
            mappings.push(PushRef {
                source,
                destination,
                force,
            });
        }
    }
    let mut matching = false;
    if push.all && (!mappings.is_empty() || push.tags) {
        return Err(Error::Protocol(
            "--all cannot be combined with refspecs or tags",
        ));
    }
    if mirror {
        for (name, &id) in &local {
            if name.starts_with(b"refs/") && !crate::store::refs::is_per_worktree(name) {
                specs.insert(name.clone(), id);
            }
        }
    } else if mappings.is_empty() && !push.tags {
        let mode = if push.send_pack {
            b"matching".as_slice()
        } else {
            settings
                .value(b"push", None, b"default")
                .unwrap_or(b"current")
        };
        matching = !push.all && mode == b"matching";
        if matching || push.all {
            for name in local.keys().filter(|n| n.starts_with(b"refs/heads/")) {
                mappings.push(PushRef {
                    source: name,
                    destination: name,
                    force: false,
                });
            }
        } else {
            let branch = branch
                .as_deref()
                .ok_or(Error::Protocol("push on detached HEAD requires a refspec"))?;
            let upstream_remote = settings
                .value(b"branch", short, b"remote")
                .unwrap_or(b"origin");
            let dest = match mode {
                b"nothing" => return Err(Error::Protocol("push.default is nothing")),
                b"current" => branch,
                b"simple" if upstream_remote != remote => branch,
                b"upstream" | b"tracking" | b"simple" => {
                    if upstream_remote != remote {
                        return Err(Error::Protocol("not the upstream remote"));
                    }
                    let mut merges = entries
                        .iter()
                        .filter(|e| {
                            e.section.as_ref() == b"branch"
                                && e.subsection.as_deref() == short
                                && e.name == b"merge"
                        })
                        .filter_map(|e| e.value.as_deref());
                    let upstream = merges
                        .next()
                        .ok_or(Error::Protocol("current branch has no upstream"))?;
                    if merges.next().is_some() || (mode == b"simple" && upstream != branch) {
                        return Err(Error::Protocol(
                            "upstream is ambiguous or differs from current branch",
                        ));
                    }
                    upstream
                }
                _ => return Err(Error::Protocol("invalid push.default")),
            };
            mappings.push(PushRef {
                source: branch,
                destination: dest,
                force: false,
            });
        }
    }
    // Expand a single wildcard on each side against the same local snapshot
    // used for lease checks. Never turn an unmatched pattern into a default push.
    let mut expanded = Vec::new();
    for spec in &mappings {
        if !spec.source.contains(&b'*') && !spec.destination.contains(&b'*') {
            continue;
        }
        for pattern in [spec.source, spec.destination] {
            if !pattern.contains(&b'*')
                || validate_refname(&super::transfer::substitute(pattern, b"sample")).is_err()
            {
                return Err(Error::Protocol("invalid wildcard push refspec"));
            }
        }
        for name in local.keys() {
            if let Some(value) = super::transfer::capture(spec.source, name) {
                if expanded.len() >= wire::MAX_REFS {
                    return Err(Error::Protocol("push exceeds the ref limit"));
                }
                expanded.push((
                    name,
                    super::transfer::substitute(spec.destination, value),
                    spec.force,
                ));
            }
        }
    }
    mappings.retain(|spec| !spec.source.contains(&b'*'));
    mappings.extend(expanded.iter().map(|(source, destination, force)| PushRef {
        source,
        destination,
        force: *force,
    }));
    for spec in mappings {
        if spec.source.is_empty() && !spec.destination.starts_with(b"refs/") {
            destination(&BTreeMap::new(), spec.destination)?;
            if !deletions.insert(spec.destination) {
                return Err(Error::Protocol("duplicate push destination"));
            }
            continue;
        }
        let dest = if spec.source == b"HEAD" && spec.destination == b"HEAD" {
            branch
                .clone()
                .ok_or(Error::Protocol("detached HEAD requires a push destination"))?
        } else {
            destination(&local, spec.destination)?
        };
        order.push(dest.clone());
        if specs.contains_key(&dest) {
            return Err(Error::Protocol("duplicate push destination"));
        }
        if spec.force {
            forced.insert(dest.clone());
        }
        let id = if spec.source.is_empty() {
            null
        } else {
            let id = match repo.resolve(BStr::new(spec.source)) {
                Err(crate::Error::Store(e)) if matches!(*e, crate::store::Error::MissingRef(_)) => {
                    return Err(Error::Rejected("source refspec does not match any ref"));
                }
                result => result?,
            };
            if dest.starts_with(b"refs/heads/") && reader.read(id.oid())?.kind != ObjectKind::Commit
            {
                return Err(Error::Protocol("push branch source must be a commit"));
            }
            id
        };
        if (options.pre_push.is_some() || push.porcelain || includes || push.set_upstream)
            && !spec.source.is_empty()
        {
            // Prefer a resolved source ref, but preserve revision expressions.
            let source = [b"refs/heads/".as_slice(), b"refs/tags/"]
                .into_iter()
                .map(|prefix| [prefix, spec.source].concat())
                .find(|name| local.get(name) == Some(&id))
                .unwrap_or_else(|| spec.source.to_vec());
            push_sources.insert(dest.clone(), source);
        }
        specs.insert(dest, id);
    }
    if push.tags {
        for (name, &id) in local.range(b"refs/tags/".to_vec()..) {
            if !name.starts_with(b"refs/tags/") {
                break;
            }
            specs.entry(name.clone()).or_insert(id);
        }
    }
    if specs.len() + deletions.len() > wire::MAX_REFS {
        return Err(Error::Protocol("push exceeds the ref limit"));
    }

    let tracking_name = |name: &[u8]| tracking.iter().find_map(|spec| spec.destination(name));
    let tracking_value = |name: &[u8]| {
        tracking_name(name)
            .and_then(|name| local.get(&name).copied())
            .unwrap_or(null)
    };
    let mut explicit = BTreeMap::new();
    let mut lease_all = false;
    for lease in push.leases {
        match lease {
            Lease::Tracking => lease_all = true,
            Lease::Ref { name, expected } => {
                let value = match expected {
                    Some(b"") => Some(null),
                    Some(revision) => Some(repo.parse_ref_edit_oid(BStr::new(revision))?),
                    None => None,
                };
                if explicit.insert(*name, value).is_some() {
                    return Err(Error::Protocol("duplicate push lease"));
                }
            }
        }
    }

    let cancel = &options.cancellation;
    let mut prepare = |advertisement: &ReceiveAdvertisement| {
        let remote = advertised_ids(advertisement);
        if if_asked && advertisement.push_cert {
            return Err(rgit_kernel::transport::Refusal::Signing.into());
        }
        let mut specs = specs.clone();
        if mirror {
            // Only delete names observed in the same advertisement as the
            // expected old IDs. HEAD and per-worktree refs are never mirrored.
            for name in remote.keys() {
                if name.starts_with(b"refs/") && !crate::store::refs::is_per_worktree(name) {
                    if validate_refname(name).is_err() {
                        return Err(Error::Protocol("invalid advertised mirror ref"));
                    }
                    specs.entry(name.clone()).or_insert(null);
                }
            }
            if specs.len() > wire::MAX_REFS {
                return Err(Error::Protocol("mirror exceeds the ref limit"));
            }
        }
        if matching {
            specs.retain(|name, _| remote.contains_key(name));
            if specs.is_empty() {
                return Err(Error::Protocol("no matching branches to push"));
            }
        }
        for short in &deletions {
            let name = destination(&remote, short)?;
            // Short names must resolve against the advertisement. A fully
            // qualified deletion can instead test absence with a lease.
            if !remote.contains_key(&name) {
                return Err(Error::Rejected("remote ref does not exist"));
            }
            if specs.insert(name, null).is_some() {
                return Err(Error::Protocol("duplicate push destination"));
            }
        }
        let mut leases = BTreeMap::new();
        let mut exact = BTreeSet::new();
        for (&name, &value) in &explicit {
            let name = if deletions.contains(name) {
                destination(&remote, name)?
            } else {
                destination(&local, name)?
            };
            if value.is_some() {
                exact.insert(name.clone());
            }
            let value = value.unwrap_or_else(|| tracking_value(&name));
            if leases.insert(name, value).is_some() {
                return Err(Error::Protocol("duplicate push lease"));
            }
        }
        if lease_all {
            for name in specs.keys() {
                leases
                    .entry(name.clone())
                    .or_insert_with(|| tracking_value(name));
            }
        }
        let (mut updates, mut statuses) = plan_updates(
            repo,
            advertisement,
            &specs,
            &leases,
            push.force || mirror,
            &forced,
            cancel,
        )?;
        if includes {
            let mut rejected = BTreeSet::new();
            for update in &updates {
                let name = &update.name;
                let source = match push_sources.get(name).map(Vec::as_slice) {
                    Some(b"HEAD") => branch.as_deref(),
                    other => other,
                };
                if leases.contains_key(name)
                    && !exact.contains(name)
                    && update.old != null.oid()
                    && update.new != null.oid()
                    && let Some(source) = source
                    && source.starts_with(b"refs/heads/")
                    && !reflog_includes(repo, source, update.old.into(), cancel)?
                {
                    rejected.insert(name.clone());
                    statuses.insert(
                        name.clone(),
                        PushStatus::Rejected(b"remote ref updated since checkout".to_vec()),
                    );
                }
            }
            updates.retain(|u| !rejected.contains(&u.name));
        }
        if push.atomic
            && statuses
                .values()
                .any(|status| matches!(status, PushStatus::Rejected(_)))
        {
            for update in updates.drain(..) {
                statuses.insert(
                    update.name,
                    PushStatus::Rejected(ATOMIC_PUSH_FAILED.to_vec()),
                );
            }
        }
        if !options.skip_pre_push
            && let Some(hook) = options.pre_push.as_deref()
        {
            use std::io::Write;
            let mut payload = Vec::new();
            for update in &updates {
                let source = if update.new == null.oid() {
                    b"(delete)".as_slice()
                } else {
                    push_sources
                        .get(&update.name)
                        .map_or(update.name.as_slice(), Vec::as_slice)
                };
                payload.write_all(source)?;
                write!(&mut payload, " {} ", ObjectId::from(update.new))?;
                payload.write_all(&update.name)?;
                writeln!(&mut payload, " {}", ObjectId::from(update.old))?;
            }
            hook.run(
                repo,
                named.as_deref().unwrap_or(remote_name),
                &url,
                &payload,
            )?;
        }
        let mut reports = Vec::new();
        if push.porcelain {
            // Existing refs follow the advertisement. New refs follow the
            // explicit refspecs, then any remaining --tags entries.
            let mut seen = BTreeSet::new();
            let mut abbreviations = repo.abbreviations(None)?;
            for name in remote.keys().chain(&order).chain(specs.keys()) {
                let Some(&new) = specs.get(name) else {
                    continue;
                };
                if !seen.insert(name) {
                    continue;
                }
                let old = remote.get(name).copied().unwrap_or(null);
                let range = !new.is_null() && !old.is_null() && !statuses.contains_key(name);
                let forced_update = range
                    && (mirror || push.force || forced.contains(name) || leases.contains_key(name))
                    && non_fast_forward(repo, name, old, new)?.is_some();
                reports.push(PushReport {
                    source: if new.is_null() {
                        Vec::new()
                    } else {
                        push_sources.get(name).unwrap_or(name).clone()
                    },
                    destination: name.clone(),
                    old: if range {
                        Some(if reader.contains_local(old.oid())? {
                            abbreviations.abbreviate(old)?
                        } else {
                            remote_abbreviation(repo, &mut reader, old)?
                        })
                    } else {
                        None
                    },
                    new: if range {
                        Some(abbreviations.abbreviate(new)?)
                    } else {
                        None
                    },
                    forced: forced_update,
                    remote_rejection: !statuses.contains_key(name),
                });
            }
        }
        if push.recurse != PushSubmodules::No && !updates.is_empty() {
            push_modules(repo, named.as_deref(), &updates, push, options, depth)?;
        }
        if push.dry_run {
            for update in updates.drain(..) {
                statuses.insert(update.name, PushStatus::Accepted);
            }
        }
        Ok((
            updates,
            (
                reports,
                specs,
                statuses,
                tag_differences(&local, &advertisement.refs),
            ),
        ))
    };
    let transfer = match Peer::open(&url, executable, options, Some(repo))? {
        Peer::Network(mut connection, ..) => wire::push(
            &mut connection,
            &boundaries,
            push_options,
            push.atomic,
            |remote| {
                let (updates, outcomes) = prepare(remote)?;
                let pack = push_pack(repo, &updates, &boundaries, remote.ofs_delta, options)?;
                Ok((updates, pack, outcomes))
            },
        ),
        Peer::Bundle(..) => return Err(Error::Protocol("cannot push to a bundle")),
        Peer::Local(destination, _) => {
            check_receiver(&destination)?;
            if !push_options.is_empty()
                && !destination
                    .config_bool("receive.advertisepushoptions")?
                    .unwrap_or(false)
            {
                return Err(Error::Protocol("remote does not support push options"));
            }
            let announced = local::list(&destination, cancel)?;
            let remote = ReceiveAdvertisement {
                hash: announced.object_format,
                refs: announced.refs,
                hash_advertised: false,
                delete_refs: true,
                ofs_delta: true,
                agent: false,
                push_options: false,
                push_cert: false,
                atomic: true,
            };
            let (updates, outcomes) = prepare(&remote)?;
            let wants = updates
                .iter()
                .map(|u| u.new)
                .filter(|id| !ObjectId::from(*id).is_null())
                .collect::<BTreeSet<_>>();
            // An annotated tag also offers the object it finally names.
            let known: BTreeSet<_> = remote
                .refs
                .iter()
                .flat_map(|r| [r.id, r.peeled])
                .flatten()
                .map(ObjectId::oid)
                .collect();
            let exact = || -> Result<_, Error> {
                Ok(local::SelectedPack::select(
                    repo,
                    &wants,
                    &known,
                    &boundaries,
                    &[],
                    true,
                    cancel,
                )?
                .map(Box::new)
                .map(LocalPack::Selected))
            };
            let selected = if wants.is_empty()
                || !boundaries.is_empty()
                || super::promisor::configured(&repo.inner)
            {
                None
            } else {
                let delta = if known.is_empty() {
                    None
                } else {
                    local_delta(repo, &destination, &wants, &known, cancel)?
                };
                match delta {
                    Some(delta) => Some(LocalPack::Delta(delta)),
                    None => exact()?,
                }
            };
            let send = |selected: Option<LocalPack>| {
                let pack = if selected.is_none() {
                    push_pack(repo, &updates, &boundaries, true, options)?
                } else {
                    Vec::new()
                };
                receive_local(
                    &destination,
                    &updates,
                    &remote.refs,
                    selected,
                    &pack,
                    push.atomic,
                    cancel,
                )
            };
            match send(selected) {
                // The receiver held an object without its closure, so the
                // pruned pack left a dependency out. Nothing was published.
                // Select by reachability from the receiver's refs alone.
                Err(Error::Protocol(INCOMPLETE_DELTA)) => send(exact()?),
                result => result,
            }
            .map(|acks| (acks, outcomes))
        }
    };
    let (mut acks, (mut reports, specs, mut statuses, tags)) = match transfer {
        Ok(report) => report,
        Err(error) => return cancel.finish(Err(error)),
    };
    let mut edits = BTreeMap::new();
    let mut upstreams = BTreeMap::new();
    for (dest, &new) in &specs {
        let status = statuses
            .remove(dest)
            .unwrap_or_else(|| match acks.refs.remove(dest) {
                Some(Some(reason)) => PushStatus::Rejected(reason),
                Some(None) if acks.unpacked => PushStatus::Accepted,
                _ => PushStatus::Unacknowledged,
            });
        if !push.dry_run
            && matches!(status, PushStatus::Accepted | PushStatus::UpToDate)
            && let Some(name) = tracking_name(dest)
        {
            let old = local.get(&name).copied();
            let new_id = (!new.is_null()).then_some(new);
            if old != new_id {
                edits.insert(
                    name.clone(),
                    RefEdit {
                        name,
                        action: new_id.map_or(RefAction::Delete, RefAction::Set),
                        expected: expectation(old),
                    },
                );
            }
        }
        if push.set_upstream
            && !push.dry_run
            && !new.is_null()
            && matches!(status, PushStatus::Accepted | PushStatus::UpToDate)
            && dest.starts_with(b"refs/heads/")
        {
            let source = match push_sources.get(dest).map(Vec::as_slice) {
                Some(b"HEAD") => branch.as_deref(),
                Some(name) => Some(name),
                None if mirror => Some(dest.as_slice()),
                None => None,
            };
            if let Some(name) = source.and_then(|name| name.strip_prefix(b"refs/heads/")) {
                upstreams.insert(name, dest.as_slice());
            }
        }
        statuses.insert(dest.clone(), status);
    }
    reports.sort_by_key(|report| match statuses[&report.destination] {
        PushStatus::UpToDate => 0,
        PushStatus::Accepted => 1,
        PushStatus::Rejected(_) | PushStatus::Unacknowledged => 2,
    });
    let tracking_error = if edits.is_empty() {
        None
    } else {
        repo.publish_transport_refs(&edits.into_values().collect::<Vec<_>>(), false, || Ok(()))
            .err()
    };
    let tracking_error = tracking_error.or_else(|| {
        if upstreams.is_empty() {
            None
        } else {
            repo.record_push_upstreams(remote_name, &upstreams)
                .err()
                .map(Error::from)
        }
    });
    Ok(PushOutcome {
        url,
        reports,
        refs: statuses,
        tags,
        tracking_error,
        additional: Vec::new(),
    })
}

// A background fetch can satisfy a tracking lease without the user ever
// having integrated the fetched tip. Walk the source branch's reflog tips
// together so shared history is visited only once.
fn reflog_includes(
    repo: &Repository,
    source: &[u8],
    old: ObjectId,
    cancel: &Cancellation,
) -> Result<bool, Error> {
    let limits = GraphLimits::default();
    let rows = repo
        .inner
        .read_reflog(source, limits.max_commits)?
        .unwrap_or_default();
    let mut pending: Vec<_> = rows.into_iter().map(|row| row.new).collect();
    let mut seen = BTreeSet::new();
    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    let mut links = 0;
    while let Some(id) = pending.pop() {
        cancel.check()?;
        if id == old {
            return Ok(true);
        }
        if !seen.insert(id) || id.is_null() {
            continue;
        }
        let object = match reader.read(id.oid()) {
            Err(crate::store::Error::MissingObject(_)) => continue,
            result => result?,
        };
        let parents = crate::graph::commit_parents(&object.data, repo.object_hash())?;
        links += parents.len();
        if seen.len() > limits.max_commits || links > limits.max_parent_links {
            return Err(Error::Protocol("inclusion check exceeds graph limits"));
        }
        pending.extend(parents);
    }
    Ok(false)
}

// The advertised old tip can be absent locally on forced updates. Its
// shortest unique prefix ends at the first length with no local match.
fn remote_abbreviation(
    repo: &Repository,
    reader: &mut ReadSession<&crate::store::odb::ObjectDatabase>,
    old: ObjectId,
) -> Result<String, Error> {
    let full = old.to_string();
    let min = match repo.config_value("core.abbrev") {
        Some(b"no") => return Ok(full),
        Some(bytes) => std::str::from_utf8(bytes)
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(7),
        None => 7,
    };
    for len in min.max(4)..full.len() {
        match reader.resolve_prefix(&full.as_bytes()[..len]) {
            Ok(None) => return Ok(full[..len].to_owned()),
            Ok(Some(_))
            | Err(crate::store::Error::Malformed("ambiguous abbreviated object ID")) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(full)
}

fn destination(local: &BTreeMap<Vec<u8>, ObjectId>, name: &[u8]) -> Result<Vec<u8>, Error> {
    let full = if name.starts_with(b"refs/") {
        name.to_vec()
    } else {
        let branch = [b"refs/heads/", name].concat();
        let tag = [b"refs/tags/", name].concat();
        match (local.contains_key(&branch), local.contains_key(&tag)) {
            (true, true) => return Err(Error::Protocol("ambiguous push destination")),
            (false, true) => tag,
            _ => branch,
        }
    };
    if !(full.starts_with(b"refs/heads/")
        || full.starts_with(b"refs/tags/")
        || full.starts_with(b"refs/namespaces/"))
        || validate_refname(&full).is_err()
    {
        return Err(Error::Protocol(
            "push destination must name a branch, tag or namespaced ref",
        ));
    }
    Ok(full)
}

fn advertised_ids(advertisement: &ReceiveAdvertisement) -> BTreeMap<Vec<u8>, ObjectId> {
    advertisement
        .refs
        .iter()
        .filter_map(|reference| reference.id.map(|id| (reference.name.clone(), id)))
        .collect()
}

type Statuses = BTreeMap<Vec<u8>, PushStatus>;

fn plan_updates(
    repo: &Repository,
    advertisement: &ReceiveAdvertisement,
    specs: &BTreeMap<Vec<u8>, ObjectId>,
    leases: &BTreeMap<Vec<u8>, ObjectId>,
    force: bool,
    forced: &BTreeSet<Vec<u8>>,
    cancel: &Cancellation,
) -> Result<(Vec<ReceiveUpdate>, Statuses), Error> {
    let hash = repo.object_hash();
    if advertisement.hash != hash {
        return Err(Error::Protocol(
            "remote object format differs from local repository",
        ));
    }
    let remote: BTreeMap<_, _> = advertisement
        .refs
        .iter()
        .filter_map(|r| r.id.map(|id| (r.name.as_slice(), id)))
        .collect();
    let mut statuses = BTreeMap::new();
    let mut updates = Vec::new();
    for (name, &new) in specs {
        cancel.check()?;
        let old = remote
            .get(name.as_slice())
            .copied()
            .unwrap_or(ObjectId::null(hash));
        let lease = leases.get(name).copied();
        let status = if new == old && !new.is_null() {
            Some(PushStatus::UpToDate)
        } else if lease.is_some_and(|lease| lease != old) {
            Some(PushStatus::Rejected(b"stale info".to_vec()))
        } else if new.is_null() && !advertisement.delete_refs {
            Some(PushStatus::Rejected(
                b"remote does not support deletion".to_vec(),
            ))
        } else if !old.is_null()
            && !new.is_null()
            && !force
            && !forced.contains(name)
            && lease.is_none()
        {
            non_fast_forward(repo, name, old, new)?.map(PushStatus::Rejected)
        } else {
            None
        };
        if let Some(status) = status {
            statuses.insert(name.clone(), status);
        } else {
            updates.push(ReceiveUpdate {
                name: name.clone(),
                old: old.oid(),
                new: new.oid(),
            });
        }
    }
    Ok((updates, statuses))
}

// Inspect commits selected for publication, including intermediate pins
// that no longer occur at the tip. The index may describe a different tree.
fn push_modules(
    repo: &Repository,
    remote: Option<&[u8]>,
    updates: &[ReceiveUpdate],
    push: PushOptions<'_>,
    options: &Options,
    depth: usize,
) -> Result<(), Error> {
    let modules = repo.submodule_populated()?;
    if modules.is_empty() {
        return Ok(());
    }
    let mut pins = BTreeMap::<Vec<u8>, BTreeSet<ObjectId>>::new();
    for update in updates {
        let new = ObjectId::from(update.new);
        if new.is_null() || !update.name.starts_with(b"refs/heads/") {
            continue;
        }
        let old = ObjectId::from(update.old);
        let range = if old.is_null() {
            new.to_string()
        } else {
            format!("{old}..{new}")
        };
        let history = repo.rev_list(
            &[BStr::new(range.as_bytes())],
            &Default::default(),
            GraphLimits::default(),
        )?;
        for commit in history.commits {
            options.cancellation.check()?;
            for row in repo.tree_entries_at(repo.inner.shared(), commit.id)? {
                if row.mode == 0o160000 {
                    pins.entry(row.path).or_default().insert(row.id);
                }
            }
        }
    }
    for module in modules {
        let Some(required) = pins.get(&module.path) else {
            continue;
        };
        let child = module.repo;
        let refs = local_refs(&child)?;
        let tips = refs
            .iter()
            .filter(|(name, _)| name.starts_with(b"refs/remotes/"))
            .map(|(_, id)| *id)
            .collect::<BTreeSet<_>>();
        if tips.is_empty() {
            continue;
        }
        let contains = |pin: ObjectId, tip: ObjectId| -> Result<bool, Error> {
            Ok(pin == tip
                || child.is_ancestor(
                    BStr::new(pin.to_string().as_bytes()),
                    BStr::new(tip.to_string().as_bytes()),
                    GraphLimits::default(),
                )?)
        };
        let mut missing = false;
        for &pin in required {
            let mut found = false;
            for &tip in &tips {
                if contains(pin, tip)? {
                    found = true;
                    break;
                }
            }
            if !found {
                if push.recurse == PushSubmodules::Check {
                    return Err(Error::Protocol(
                        "submodule changes cannot be found on any remote",
                    ));
                }
                let head = child
                    .inner
                    .head_id()?
                    .ok_or(Error::Protocol("submodule has no HEAD"))?;
                if !contains(pin, head.into())? {
                    return Err(Error::Protocol(
                        "submodule branch does not contain the required commit",
                    ));
                }
                missing = true;
            }
        }
        if missing {
            let next = options.for_module(module.worktree);
            let result = push_raw(
                &super::TransportRepository(child),
                remote,
                &[],
                PushOptions {
                    recurse: push.recurse,
                    dry_run: push.dry_run,
                    ..Default::default()
                },
                &next,
                depth + 1,
            )?;
            if std::iter::once(&result)
                .chain(&result.additional)
                .any(|result| {
                    result.tracking_error.is_some()
                        || result
                            .refs
                            .values()
                            .any(|s| !matches!(s, PushStatus::Accepted | PushStatus::UpToDate))
                })
            {
                return Err(Error::Protocol("submodule push failed"));
            }
        }
    }
    Ok(())
}

fn non_fast_forward(
    repo: &Repository,
    name: &[u8],
    old: ObjectId,
    new: ObjectId,
) -> Result<Option<Vec<u8>>, Error> {
    if name.starts_with(b"refs/tags/") {
        return Ok(Some(b"tag already exists".to_vec()));
    }
    match repo.is_ancestor(
        BStr::new(old.to_string().as_bytes()),
        BStr::new(new.to_string().as_bytes()),
        GraphLimits::default(),
    ) {
        Ok(true) => Ok(None),
        Ok(false) => Ok(Some(b"non-fast-forward".to_vec())),
        Err(crate::Error::Store(error))
            if matches!(*error, crate::store::Error::MissingObject(_)) =>
        {
            Ok(Some(b"fetch first (remote tip is unavailable)".to_vec()))
        }
        Err(crate::Error::MissingObject(_)) => {
            Ok(Some(b"fetch first (remote tip is unavailable)".to_vec()))
        }
        Err(error) => Err(error.into()),
    }
}

fn check_receiver(repo: &Repository) -> Result<(), Error> {
    let common = repo.inner.shared();
    if repo.inner.git_dir() != repo.inner.common_dir() || common.lstat(b"worktrees")?.is_some() {
        return Err(Error::Protocol(
            "local push to a repository with linked worktrees is unsupported",
        ));
    }
    check_hooks(
        repo,
        &[
            b"pre-receive",
            b"update",
            b"proc-receive",
            b"post-receive",
            b"post-update",
            b"push-to-checkout",
            b"reference-transaction",
        ],
    )?;
    for entry in super::configuration(repo) {
        if entry.section.as_ref() == b"receive"
            && entry.subsection.is_none()
            && entry.name == b"advertisepushoptions"
        {
            crate::store::config::boolean(entry)?;
            continue;
        }
        if matches!(entry.section.as_ref(), b"receive" | b"transfer") {
            return Err(Error::Protocol(
                "local receive configuration is unsupported",
            ));
        }
    }
    Ok(())
}

enum LocalPack {
    Selected(Box<local::SelectedPack>),
    Delta(LocalDelta),
}

// A pack pruned by receiver membership failed validation on a missing
// dependency before anything was published.
const INCOMPLETE_DELTA: &str = "receiver holds an object without its closure";

/// A small update can be selected by querying the receiver directly.
/// Keep the decoded changes only up to a fixed budget. Larger transfers
/// use the streaming compressed-record selector.
pub(super) struct LocalDelta {
    // Receiver tip -> authenticated ancestors encountered by the sender.
    common: BTreeMap<Oid, BTreeSet<Oid>>,
    hash: rgit_kernel::oid::HashKind,
    objects: Vec<(Oid, crate::store::odb::Object)>,
}

impl LocalDelta {
    pub(super) fn common_commits(&self) -> impl Iterator<Item = Oid> + '_ {
        self.common.values().flatten().copied()
    }

    pub(super) fn write(
        self,
        out: &mut impl Write,
        cancel: &Cancellation,
    ) -> Result<Vec<u8>, Error> {
        let sink = std::io::BufWriter::with_capacity(64 * 1024, out);
        let stream = crate::store::pack::PackStream::start(sink, self.hash, self.objects.len())?;
        let mut writer =
            PackWriter::new(stream, wire::MAX_STREAM_PACK - self.hash.byte_len() as u64);
        for (id, object) in self.objects {
            cancel.check()?;
            writer.add(id, object)?;
        }
        let (stream, _, entries) = writer.finish()?;
        Ok(crate::store::pack::transfer::encode_index(
            stream.finish()?,
            &entries,
        )?)
    }
}

pub(super) fn local_delta(
    source: &Repository,
    destination: &Repository,
    wants: &BTreeSet<Oid>,
    haves: &BTreeSet<Oid>,
    cancel: &Cancellation,
) -> Result<Option<LocalDelta>, Error> {
    let hash = source.object_hash();
    if source.object_hash() != destination.object_hash()
        || haves.is_empty()
        || super::promisor::configured(&destination.inner)
        || !shallow::read(destination, destination.inner.shared())?.is_empty()
    {
        return Ok(None);
    }
    let db = source.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    if source.config_bool("pack.usebitmaps")? != Some(false)
        && let Some(files) =
            crate::store::bitmap::BitmapFiles::open(&source.inner.shared().sub(b"objects")?)?
    {
        let covered = || {
            files
                .query(
                    &db,
                    hash,
                    &wants.iter().copied().collect::<Vec<_>>(),
                    &haves.iter().copied().collect::<Vec<_>>(),
                    crate::store::bitmap::Query::Transfer,
                )
                .map(|answer| answer.is_some())
        };
        // A loose tip usually postdates the bitmap. Overlap the bounded
        // read-only walk with validation, but always join before staging.
        // A covered tip or a malformed map takes precedence over the walk.
        if wants.len() == 1 && wants.first().is_some_and(|&id| reader.may_be_loose(id)) {
            return std::thread::scope(|scope| {
                let bitmap = std::thread::Builder::new().spawn_scoped(scope, covered)?;
                let pending = walk_local_delta(reader, destination, wants, haves, cancel);
                if bitmap
                    .join()
                    .map_err(|_| Error::Protocol("bitmap reader panicked"))??
                {
                    Ok(None)
                } else {
                    pending
                }
            });
        }
        if covered()? {
            return Ok(None);
        }
    }
    walk_local_delta(reader, destination, wants, haves, cancel)
}

fn walk_local_delta(
    mut reader: ReadSession<&crate::store::odb::ObjectDatabase>,
    destination: &Repository,
    wants: &BTreeSet<Oid>,
    haves: &BTreeSet<Oid>,
    cancel: &Cancellation,
) -> Result<Option<LocalDelta>, Error> {
    let hash = destination.object_hash();
    let mut receiver = ReadSession::new(destination.inner.local_object_database()?);
    let mut todo: Vec<_> = wants.iter().map(|&id| (id, None)).collect();
    let mut seen = BTreeSet::new();
    let mut objects = Vec::new();
    let mut common = BTreeMap::<Oid, BTreeSet<Oid>>::new();
    let mut ancestors = None;
    let mut remaining = 8 * 1024 * 1024usize;
    let mut edges = 0;
    while let Some((id, kind)) = todo.pop() {
        cancel.check()?;
        if !seen.insert(id) {
            continue;
        }
        // Membership only prunes the sender walk. Quarantine still
        // authenticates each omitted dependency, unless a protected
        // published snapshot holds it in place.
        if (haves.contains(&id) || kind.is_some()) && receiver.contains_local(id)? {
            if haves.contains(&id) {
                common.entry(id).or_default().insert(id);
                continue;
            }
            if kind == Some(ObjectKind::Commit) {
                // A sibling branch can join just behind an advertised tip.
                // Prove each cutoff from receiver commit bytes, retaining the
                // tip that must still be pinned when validating a push.
                if ancestors.is_none() {
                    let mut recent = BTreeMap::new();
                    for &tip in haves.iter().take(8) {
                        let mut current = tip;
                        for _ in 0..16 {
                            cancel.check()?;
                            let Ok(object) = receiver.read(current) else {
                                break;
                            };
                            if object.kind != ObjectKind::Commit {
                                break;
                            }
                            let Some(parent) = crate::graph::commit_parents(&object.data, hash)?
                                .first()
                                .copied()
                            else {
                                break;
                            };
                            current = parent.oid();
                            if recent.insert(current, tip).is_some() {
                                break;
                            }
                        }
                    }
                    ancestors = Some(recent);
                }
                if let Some(&tip) = ancestors.as_ref().and_then(|a| a.get(&id)) {
                    common.entry(tip).or_default().insert(id);
                    continue;
                }
            } else if matches!(kind, Some(ObjectKind::Tree | ObjectKind::Blob)) {
                continue;
            }
        }
        if objects.len() >= 4096 {
            return Ok(None);
        }
        let object = reader.read(id)?;
        let Some(next) = remaining.checked_sub(object.data.len()) else {
            return Ok(None);
        };
        remaining = next;
        let links = scoped_links(hash, id, &object, &Boundaries::new())?;
        edges += links.len();
        if edges > 65536 {
            return Ok(None);
        }
        todo.extend(links.into_iter().map(|(id, kind)| (id, Some(kind))));
        objects.push((id, object));
    }
    Ok(Some(LocalDelta {
        hash,
        objects,
        common,
    }))
}

fn receive_local(
    repo: &Repository,
    updates: &[ReceiveUpdate],
    advertised: &[RemoteRef],
    selected: Option<LocalPack>,
    pack: &[u8],
    atomic: bool,
    cancel: &Cancellation,
) -> Result<Acknowledgments, Error> {
    let mut acks = Acknowledgments::default();
    if updates.is_empty() {
        return Ok(acks);
    }
    let common = repo.inner.shared();
    let boundaries = shallow::read(repo, common)?;
    let edits: Vec<_> = updates
        .iter()
        .map(|update| {
            let id = ObjectId::from(update.new);
            let old = ObjectId::from(update.old);
            RefEdit {
                name: update.name.clone(),
                action: if id.is_null() {
                    RefAction::Delete
                } else {
                    RefAction::Set(id)
                },
                expected: expectation((!old.is_null()).then_some(old)),
            }
        })
        .collect();
    let root = preflight(repo)?;
    let mut pinned = Vec::new();
    let stage = if selected.is_none() && pack.is_empty() {
        None
    } else {
        let quarantine = Quarantine::new(&root)?;
        let mut file = quarantine.create_pack()?;
        let mut bases = BTreeMap::new();
        let pruned = matches!(selected, Some(LocalPack::Delta(_)));
        let index = if let Some(selected) = selected {
            Some(match selected {
                LocalPack::Selected(selected) => {
                    let (hash, entries) = selected.stage_push(&mut file, cancel)?;
                    crate::store::pack::transfer::encode_index(hash, &entries)?
                }
                LocalPack::Delta(mut delta) => {
                    bases = std::mem::take(&mut delta.common);
                    delta.write(&mut file, cancel)?
                }
            })
        } else {
            file.write_all(pack)?;
            None
        };
        crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
        drop(file);
        let refs: Vec<_> = updates
            .iter()
            .filter(|update| !ObjectId::from(update.new).is_null())
            .map(|update| RemoteRef {
                name: update.name.clone(),
                id: Some(update.new.into()),
                symref_target: None,
                peeled: None,
            })
            .collect();
        let required: Vec<_> = refs.iter().collect();
        let db = repo.inner.local_object_database()?;
        // Old branch tips are protected by the ref CAS. Other common
        // histories need an explicit pin before trimming their parents.
        let mut common_tips: BTreeSet<_> = updates
            .iter()
            .filter(|u| u.name.starts_with(b"refs/heads/") && !ObjectId::from(u.old).is_null())
            .map(|u| u.old)
            .collect();
        // A new branch may fork directly from another published head or
        // tag. Pin only direct refs actually encountered in the walk, loose
        // or packed: a held lock excludes every writer of that name. A
        // packed ref needs its directory to exist already. A contested ref
        // loses the optimization, never its lock.
        if !bases.is_empty() && boundaries.is_empty() && !repo.inner.format().reftable {
            for reference in advertised {
                let Some(id) = reference.id else { continue };
                let name = &reference.name;
                let tip = reference.peeled.unwrap_or(id).oid();
                if !bases.contains_key(&tip)
                    || common_tips.contains(&tip)
                    || !(name.starts_with(b"refs/heads/") || name.starts_with(b"refs/tags/"))
                    || reference.symref_target.is_some()
                    || updates.iter().any(|u| u.name == *name)
                {
                    continue;
                }
                let loose = common.lstat(name)?.is_some();
                if !loose {
                    let directory = name.iter().rposition(|&byte| byte == b'/').unwrap_or(0);
                    if common.lstat(&name[..directory])?.is_none() {
                        continue;
                    }
                }
                let lock = match crate::write::LockFile::acquire_at(
                    common,
                    name,
                    crate::fsx::FsyncComponent::Reference,
                ) {
                    Ok(lock) => lock,
                    Err(crate::Error::Locked(_)) => continue,
                    Err(error) => return Err(error.into()),
                };
                if common.lstat(name)?.is_some() == loose
                    && repo.inner.symbolic_reference(name, false)?.is_none()
                    && repo.inner.exact_ref_id(name)? == Some(id.oid())
                {
                    common_tips.insert(tip);
                    pinned.push(lock);
                    if pinned.len() == 8 {
                        break;
                    }
                }
            }
        }
        // Trust only cutoffs proved from one of the protected tips.
        // Quarantine accepts what their published snapshots hold in
        // place and authenticates everything else.
        let verified = bases
            .into_iter()
            .filter(|(tip, _)| common_tips.contains(tip))
            .flat_map(|(_, commits)| commits)
            .collect::<Vec<_>>();
        common_tips.extend(verified);
        let validation = Validation {
            required: &required,
            optional: &[],
            boundaries: &boundaries,
            previous: &boundaries,
            destination: Some(&db),
            filter: None,
            follow_seed_tags: false,
            common_tips: (boundaries.is_empty() && !common_tips.is_empty()).then_some(&common_tips),
            wants: &BTreeSet::new(),
            ancestry: None,
        };
        let validated = if let Some(index) = index {
            quarantine
                .validate_indexed(repo.object_hash(), index, validation, cancel, false)
                .and_then(|staged| staged.ok_or(Error::Protocol("received pack was not staged")))
        } else {
            quarantine.validate(repo.object_hash(), validation, cancel)
        };
        let (pack_id, _) = match validated {
            Err(error) if pruned && super::quarantine::missing_dependency(&error) => {
                return Err(Error::Protocol(INCOMPLETE_DELTA));
            }
            validated => validated?,
        };
        Some((quarantine, pack_id))
    };
    let _shallow_lock = shallow::Change::stage(repo, common, &boundaries, &boundaries)?;
    let publish_objects = || {
        cancel.check()?;
        for lock in &pinned {
            lock.confirm_ownership()?;
        }
        if let Some((quarantine, pack_id)) = stage {
            quarantine.install(pack_id)?;
        }
        failpoint("transport.push-before-refs")?;
        Ok(())
    };
    let log = TransportLog {
        committer: super::transfer::log_identity(repo)?,
        messages: edits
            .iter()
            .filter(|edit| matches!(edit.action, RefAction::Set(_)))
            .map(|edit| (edit.name.clone(), b"push".to_vec()))
            .collect(),
    };
    if atomic && edits.len() > 1 && repo.inner.transport_reftable()?.is_none() {
        // One packed-refs replacement after preserving shadowed loose values
        // publishes the whole files-backend batch, with receiver reflogs
        // staged via lock-then-rename under the held ref locks.
        publish_local_atomic_files_refs(repo, &edits, &log, publish_objects)?;
    } else {
        // Like Git's receive-pack, record a `push` reflog line for each
        // updated reference, subject to the receiver's core.logAllRefUpdates.
        // Single-ref pushes and all reftable pushes are already atomic here.
        repo.publish_transport_refs_logged(&edits, true, Some(&log), publish_objects)?;
    }
    acks.unpacked = true;
    acks.refs
        .extend(updates.iter().map(|update| (update.name.clone(), None)));
    Ok(acks)
}

#[derive(Clone, Copy)]
enum AtomicLogMode {
    Never,
    Normal,
    Always,
}

impl AtomicLogMode {
    fn from_repo(repo: &Repository) -> Result<Self, Error> {
        match repo.config_bool("core.logAllRefUpdates") {
            Ok(Some(true)) => Ok(Self::Normal),
            Ok(Some(false)) => Ok(Self::Never),
            Ok(None) if repo.is_bare() => Ok(Self::Never),
            Ok(None) => Ok(Self::Normal),
            Err(error) => match repo.config_value("core.logAllRefUpdates") {
                Some(value) if value.eq_ignore_ascii_case(b"always") => Ok(Self::Always),
                _ => Err(error.into()),
            },
        }
    }

    fn creates(self, name: &[u8]) -> bool {
        match self {
            Self::Always => true,
            Self::Normal => {
                name == b"HEAD"
                    || name.starts_with(b"refs/heads/")
                    || name.starts_with(b"refs/remotes/")
                    || name.starts_with(b"refs/notes/")
            }
            Self::Never => false,
        }
    }
}

enum AtomicLooseRef {
    Direct(ObjectId),
    Symbolic(Vec<u8>),
}

fn read_atomic_loose(
    anchor: &crate::fsx::Anchor,
    rel: &[u8],
    hash: rgit_kernel::oid::HashKind,
) -> Result<Option<AtomicLooseRef>, Error> {
    let Some(meta) = anchor.lstat(rel)? else {
        return Ok(None);
    };
    if !matches!(meta.kind, crate::fsx::Kind::File { .. }) {
        return Err(Error::Protocol("ref path is not a regular file"));
    }
    let Some(bytes) = crate::store::read_optional(anchor, rel, 64 * 1024)? else {
        return Ok(None);
    };
    let trimmed = bytes.trim_ascii_end();
    if let Some(target) = trimmed.strip_prefix(b"ref:") {
        let target = target.trim_ascii_start();
        if target.is_empty() {
            return Err(Error::Protocol("malformed symbolic ref"));
        }
        return Ok(Some(AtomicLooseRef::Symbolic(target.to_vec())));
    }
    let id = ObjectId::from_hex(trimmed)?;
    if id.oid().kind() != hash {
        return Err(Error::Protocol("ref object format mismatch"));
    }
    Ok(Some(AtomicLooseRef::Direct(id)))
}

fn preflight_anchored_path(anchor: &crate::fsx::Anchor, rel: &[u8]) -> Result<(), Error> {
    for (index, &byte) in rel.iter().enumerate() {
        if byte == b'/'
            && let Some(meta) = anchor.lstat(&rel[..index])?
            && meta.kind != crate::fsx::Kind::Dir
        {
            return Err(Error::Protocol("path component conflict"));
        }
    }
    if let Some(meta) = anchor.lstat(rel)?
        && !matches!(meta.kind, crate::fsx::Kind::File { .. })
    {
        return Err(Error::Protocol("target path is not a regular file"));
    }
    Ok(())
}

fn sync_ref_parent(anchor: &crate::fsx::Anchor, rel: &[u8]) -> Result<(), Error> {
    let component = crate::fsx::FsyncComponent::Reference;
    if let Some(end) = rel.iter().rposition(|&b| b == b'/') {
        anchor.sub(&rel[..end])?.sync_component(component)?;
    } else {
        anchor.sync_component(component)?;
    }
    Ok(())
}

fn format_push_reflog_line(
    old: ObjectId,
    new: ObjectId,
    committer: &crate::write::Signature,
    message: &[u8],
) -> Vec<u8> {
    let mut line = format!("{} {} ", old.to_hex(), new.to_hex()).into_bytes();
    line.extend_from_slice(&committer.name);
    line.extend_from_slice(b" <");
    line.extend_from_slice(&committer.email);
    line.extend_from_slice(b"> ");
    let sign = if committer.offset_minutes < 0 {
        '-'
    } else {
        '+'
    };
    let abs = committer.offset_minutes.unsigned_abs();
    let (hh, mm) = (abs / 60, abs % 60);
    line.extend_from_slice(format!("{} {sign}{hh:02}{mm:02}", committer.seconds).as_bytes());
    if !message.is_empty() {
        line.push(b'\t');
        for &byte in message {
            line.push(if byte == b'\n' || byte == b'\r' {
                b' '
            } else {
                byte
            });
        }
    }
    line.push(b'\n');
    line
}

fn encode_local_atomic_packed(refs: &BTreeMap<Vec<u8>, Oid>) -> Result<Vec<u8>, Error> {
    const REF_COUNT_LIMIT: usize = 1_000_000;
    const PACKED_REFS_LIMIT: usize = 64 * 1024 * 1024;
    if refs.len() > REF_COUNT_LIMIT {
        return Err(Error::Protocol("atomic packed refs exceed count limit"));
    }
    let mut bytes = b"# pack-refs with: sorted\n".to_vec();
    for (name, id) in refs {
        if bytes.len() + name.len() + id.as_bytes().len() * 2 + 2 > PACKED_REFS_LIMIT {
            return Err(Error::Protocol("atomic packed refs exceed size limit"));
        }
        bytes.extend_from_slice(ObjectId::from(*id).to_string().as_bytes());
        bytes.push(b' ');
        bytes.extend_from_slice(name);
        bytes.push(b'\n');
    }
    Ok(bytes)
}

/// Atomically publish a multi-ref local push on a files receiver while
/// staging and publishing receiver reflogs under the held ref locks via
/// lock-then-rename with fail-closed rollback on pre-publication failure.
fn publish_local_atomic_files_refs(
    repo: &Repository,
    edits: &[RefEdit],
    log: &TransportLog,
    publish_objects: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    use crate::write::{LockFile, RefExpectation};

    const PACKED_REFS_LIMIT: usize = 64 * 1024 * 1024;
    const MAX_REFLOG_BYTES: usize = 64 * 1024 * 1024;

    let anchor = repo.inner.shared();
    let git = repo.inner.git_anchor();
    let hash = repo.object_hash();
    let log_mode = AtomicLogMode::from_repo(repo)?;

    // Preflight every edit and reflog path shape before taking any lock or writing.
    // Exact reflog file existence is decided below under the held per-ref locks.
    let mut names = BTreeSet::new();
    for edit in edits {
        let name = edit.name.as_slice();
        if !name.starts_with(b"refs/")
            || crate::store::refs::is_per_worktree(name)
            || validate_refname(name).is_err()
            || !names.insert(name)
            || matches!(edit.expected, RefExpectation::Any)
            || matches!(edit.action, RefAction::Verify)
        {
            return Err(Error::Protocol("invalid atomic transport ref transaction"));
        }
        preflight_anchored_path(anchor, name)?;
        let log_path = [b"logs/", name].concat();
        match edit.action {
            RefAction::Set(new) => {
                if new.oid().kind() != hash || new.is_null() {
                    return Err(Error::Protocol("invalid target object id"));
                }
                if log.messages.contains_key(name) {
                    preflight_anchored_path(anchor, &log_path)?;
                }
            }
            RefAction::Delete => {
                if anchor.lstat(&log_path)?.is_some() {
                    preflight_anchored_path(anchor, &log_path)?;
                }
            }
            RefAction::Verify => {
                return Err(Error::Protocol("invalid atomic ref action"));
            }
        }
    }

    let mut created_dirs: Vec<(Vec<u8>, crate::fsx::FileId)> = Vec::new();
    let ensure_parent_dirs =
        |path: &[u8], created: &mut Vec<(Vec<u8>, crate::fsx::FileId)>| -> Result<(), Error> {
            for (index, &byte) in path.iter().enumerate() {
                if byte == b'/' && anchor.mkdir(&path[..index])? {
                    let dir = path[..index].to_vec();
                    let identity = anchor.sub(&dir)?.id()?;
                    sync_ref_parent(anchor, &dir)?;
                    created.push((dir, identity));
                }
            }
            Ok(())
        };

    let operation = (|| -> Result<(), Error> {
        let head_lock = repo.inner.lock_ref(git, b"HEAD")?;
        if let Some(AtomicLooseRef::Symbolic(target)) = read_atomic_loose(git, b"HEAD", hash)?
            && edits.iter().any(|edit| {
                edit.name == target && (!repo.is_bare() || matches!(edit.action, RefAction::Delete))
            })
        {
            return Err(Error::Protocol("push would change the checked-out branch"));
        }

        let mut packed_lock = repo.inner.lock_ref(anchor, b"packed-refs")?;
        let packed_bytes = crate::store::read_optional(anchor, b"packed-refs", PACKED_REFS_LIMIT)?
            .unwrap_or_default();
        let mut packed: BTreeMap<Vec<u8>, Oid> =
            crate::store::refs::parse_packed(&packed_bytes, hash)?
                .into_iter()
                .map(|(name, entry)| (name, entry.oid))
                .collect();
        let mut final_names: BTreeSet<Vec<u8>> = repo
            .inner
            .reference_names_and_ids()?
            .into_iter()
            .map(|reference| reference.name)
            .collect();

        let mut locks = Vec::with_capacity(edits.len());
        let mut loose = Vec::new();
        for edit in edits {
            let name = edit.name.as_slice();
            ensure_parent_dirs(name, &mut created_dirs)?;
            let lock = repo.inner.lock_ref(anchor, name)?;
            let original = anchor.lstat(name)?;
            let actual = match read_atomic_loose(anchor, name, hash)? {
                Some(AtomicLooseRef::Direct(id)) => {
                    let meta = original.ok_or(Error::Protocol("atomic loose ref changed"))?;
                    packed.insert(name.to_vec(), id.oid());
                    loose.push((locks.len(), name, meta));
                    Some(id.oid())
                }
                Some(AtomicLooseRef::Symbolic(_)) => {
                    return Err(Error::Protocol("symbolic transport destination"));
                }
                None => packed.get(name).copied(),
            };
            let expected = match edit.expected {
                RefExpectation::MustEqual(id) => Some(id.oid()),
                RefExpectation::MustNotExist | RefExpectation::Any => None,
            };
            if actual != expected {
                return Err(Error::Protocol("atomic destination changed"));
            }
            match edit.action {
                RefAction::Set(_) => {
                    final_names.insert(name.to_vec());
                }
                RefAction::Delete => {
                    final_names.remove(name);
                }
                RefAction::Verify => {
                    return Err(Error::Protocol("invalid atomic ref action"));
                }
            }
            locks.push(lock);
        }

        for edit in edits
            .iter()
            .filter(|edit| matches!(edit.action, RefAction::Set(_)))
        {
            let name = edit.name.as_slice();
            let descendant = [name, b"/"].concat();
            if name
                .iter()
                .enumerate()
                .any(|(index, &byte)| byte == b'/' && final_names.contains(&name[..index]))
                || final_names
                    .range(descendant.clone()..)
                    .next()
                    .is_some_and(|next| next.starts_with(&descendant))
            {
                return Err(Error::Protocol("atomic ref namespace collision"));
            }
        }

        // Determine reflog targets and stage all receiver reflog updates under
        // the held per-ref locks before publishing objects or packed-refs so
        // concurrent log creation cannot be missed and any failure rolls back.
        let mut staged_logs = Vec::new();
        let mut delete_logs = Vec::new();
        for edit in edits {
            let name = edit.name.as_slice();
            let log_path = [b"logs/", name].concat();
            match edit.action {
                RefAction::Set(new) => {
                    if let Some(message) = log.messages.get(name) {
                        preflight_anchored_path(anchor, &log_path)?;
                        let exists = anchor.lstat(&log_path)?.is_some();
                        if exists || log_mode.creates(name) {
                            let old = match edit.expected {
                                RefExpectation::MustEqual(old) => old,
                                RefExpectation::MustNotExist | RefExpectation::Any => {
                                    ObjectId::null(hash)
                                }
                            };
                            ensure_parent_dirs(&log_path, &mut created_dirs)?;
                            let mut log_lock = LockFile::acquire_at(
                                anchor,
                                &log_path,
                                crate::fsx::FsyncComponent::Reference,
                            )?;
                            let observed = anchor.lstat(&log_path)?;
                            let existing =
                                crate::store::read_optional(anchor, &log_path, MAX_REFLOG_BYTES)?
                                    .unwrap_or_default();
                            let line = format_push_reflog_line(old, new, &log.committer, message);
                            if !existing.is_empty() {
                                log_lock.write_all(&existing)?;
                            }
                            log_lock.write_all(&line)?;
                            log_lock.sync_content()?;
                            staged_logs.push((log_path, log_lock, observed));
                        }
                    }
                }
                RefAction::Delete => {
                    if anchor.lstat(&log_path)?.is_some() {
                        preflight_anchored_path(anchor, &log_path)?;
                        let log_lock = LockFile::acquire_at(
                            anchor,
                            &log_path,
                            crate::fsx::FsyncComponent::Reference,
                        )?;
                        let observed = anchor.lstat(&log_path)?;
                        delete_logs.push((log_path, log_lock, observed));
                    }
                }
                RefAction::Verify => {
                    return Err(Error::Protocol("invalid atomic ref action"));
                }
            }
        }

        let before = if loose.is_empty() {
            None
        } else {
            Some(encode_local_atomic_packed(&packed)?)
        };
        for edit in edits {
            match edit.action {
                RefAction::Set(id) => {
                    packed.insert(edit.name.clone(), id.oid());
                }
                RefAction::Delete => {
                    packed.remove(&edit.name);
                }
                RefAction::Verify => {
                    return Err(Error::Protocol("invalid atomic ref action"));
                }
            }
        }
        let after = encode_local_atomic_packed(&packed)?;

        head_lock.confirm_ownership()?;
        for lock in &locks {
            lock.confirm_ownership()?;
        }
        for (_, lock, _) in &staged_logs {
            lock.confirm_ownership()?;
        }
        for (_, lock, _) in &delete_logs {
            lock.confirm_ownership()?;
        }
        packed_lock.confirm_ownership()?;

        failpoint("transport.refs-locked")?;
        publish_objects()?;

        if let Some(before) = before {
            packed_lock.write_all(&before)?;
            packed_lock.sync_content()?;
            packed_lock.publish_synced()?;
            packed_lock = repo.inner.lock_ref(anchor, b"packed-refs")?;
            if crate::store::read_optional(anchor, b"packed-refs", PACKED_REFS_LIMIT)?.as_deref()
                != Some(&before)
            {
                return Err(Error::Protocol(
                    "packed refs changed during atomic preparation",
                ));
            }
            let mut removed_from = BTreeSet::new();
            for (index, name, observed) in loose {
                locks[index].confirm_ownership()?;
                if anchor.lstat(name)? != Some(observed) {
                    return Err(Error::Protocol(
                        "loose ref changed during atomic preparation",
                    ));
                }
                anchor.unlink(name)?;
                if let Some(end) = name.iter().rposition(|&b| b == b'/') {
                    removed_from.insert(&name[..end]);
                }
            }
            if crate::fsx::current_fsync_policy().should_sync(crate::fsx::FsyncComponent::Reference)
            {
                for dir in removed_from {
                    anchor
                        .sub(dir)?
                        .sync_component(crate::fsx::FsyncComponent::Reference)?;
                }
            }
            failpoint("transport.atomic-packed-prepared")?;
        }

        for lock in &locks {
            lock.confirm_ownership()?;
        }
        for (_, lock, _) in &staged_logs {
            lock.confirm_ownership()?;
        }
        for (_, lock, _) in &delete_logs {
            lock.confirm_ownership()?;
        }
        packed_lock.confirm_ownership()?;

        packed_lock.write_all(&after)?;
        packed_lock.sync_content()?;

        for (log_path, log_lock, observed) in staged_logs {
            log_lock.confirm_ownership()?;
            if anchor.lstat(&log_path)? != observed {
                return Err(Error::Protocol("reflog changed during atomic push"));
            }
            log_lock.publish_synced()?;
        }
        failpoint("transport.ref-logged")?;

        for lock in &locks {
            lock.confirm_ownership()?;
        }
        packed_lock.confirm_ownership()?;
        packed_lock.publish_synced()?;

        for (log_path, log_lock, observed) in delete_logs {
            log_lock.confirm_ownership()?;
            if observed.is_some() && anchor.lstat(&log_path)? == observed {
                anchor.unlink(&log_path)?;
                sync_ref_parent(anchor, &log_path)?;
            }
        }
        Ok(())
    })();

    if operation.is_err() {
        for (dir, identity) in created_dirs.into_iter().rev() {
            if anchor
                .lstat(&dir)
                .is_ok_and(|meta| meta.is_some_and(|meta| meta.id == identity))
            {
                let _ = anchor.rmdir(&dir);
            }
        }
    }
    operation
}

fn push_pack(
    repo: &Repository,
    updates: &[ReceiveUpdate],
    boundaries: &Boundaries,
    ofs_delta: bool,
    options: &Options,
) -> Result<Vec<u8>, Error> {
    let mut roots = updates
        .iter()
        .map(|update| update.new)
        .filter(|id| !ObjectId::from(*id).is_null())
        .peekable();
    if roots.peek().is_some() {
        encode_pack(
            repo,
            roots,
            boundaries,
            &[],
            PackSelection {
                bitmap: false,
                ofs_delta,
                filter: None,
                haves: &BTreeSet::new(),
                promisor_options: Some(options),
            },
            &options.cancellation,
        )
    } else {
        Ok(Vec::new())
    }
}

pub(super) struct PackSelection<'a> {
    pub bitmap: bool,
    pub ofs_delta: bool,
    pub filter: Option<&'a super::promisor::Filter>,
    pub haves: &'a BTreeSet<Oid>,
    pub promisor_options: Option<&'a Options>,
}

pub(super) fn encode_pack(
    repo: &Repository,
    roots: impl Iterator<Item = Oid>,
    boundaries: &Boundaries,
    tags: &[&RemoteRef],
    selection: PackSelection<'_>,
    cancel: &Cancellation,
) -> Result<Vec<u8>, Error> {
    Ok(build_pack(repo, roots, boundaries, tags, selection, cancel)?.0)
}

/// Objects the receiver already has: every object reachable from its
/// advertised haves that this repository can name. Blobs are recorded from
/// tree entries without reading their content. A have this repository
/// lacks excludes only itself. Past the object bound, only the haves
/// themselves are excluded; the transfer stays correct but larger.
pub(super) fn have_closure<D: std::borrow::Borrow<crate::store::odb::ObjectDatabase>>(
    reader: &mut ReadSession<D>,
    hash: rgit_kernel::oid::HashKind,
    haves: &BTreeSet<Oid>,
    cancel: &Cancellation,
) -> Result<BTreeSet<Oid>, Error> {
    const LIMIT: usize = 1 << 20;
    let mut closure = BTreeSet::new();
    let mut todo: Vec<_> = haves.iter().map(|&oid| (oid, None)).collect();
    while let Some((oid, kind)) = todo.pop() {
        cancel.check()?;
        if !closure.insert(oid) {
            continue;
        }
        if closure.len() > LIMIT {
            return Ok(haves.clone());
        }
        if kind == Some(ObjectKind::Blob) {
            continue;
        }
        let object = match reader.read(oid) {
            Ok(object) => object,
            Err(crate::store::Error::MissingObject(missing)) if missing == oid => continue,
            Err(error) => return Err(error.into()),
        };
        todo.extend(
            scoped_links(hash, oid, &object, &Boundaries::new())?
                .into_iter()
                .map(|(id, kind)| (id, Some(kind))),
        );
    }
    Ok(closure)
}

pub(super) fn build_pack(
    repo: &Repository,
    roots: impl Iterator<Item = Oid>,
    boundaries: &Boundaries,
    tags: &[&RemoteRef],
    selection: PackSelection<'_>,
    cancel: &Cancellation,
) -> Result<(Vec<u8>, Oid, crate::store::pack::write::Entries), Error> {
    let hash = repo.object_hash();
    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    let rules = selection
        .filter
        .map(|filter| filter.sparse_rules(repo))
        .transpose()?
        .flatten();
    let sparse = rules
        .as_ref()
        .map(|rules| rules.matcher())
        .transpose()
        .map_err(|error| Error::InvalidSparseFilter(Box::new(error)))?;
    let mut visited = BTreeSet::new();
    let max_depth = selection.filter.and_then(|filter| filter.tree_depth());
    let walk_tree_occurrences = sparse.is_some() || max_depth.is_some_and(|depth| depth != 0);
    let mut visited_paths = BTreeMap::new();
    let mut path_bytes = 0;
    let roots: BTreeSet<_> = roots.collect();
    let preselected = if selection.bitmap
        && boundaries.is_empty()
        && selection.filter.is_none()
        && !super::promisor::configured(&repo.inner)
        && repo.config_bool("pack.usebitmaps")? != Some(false)
    {
        crate::store::bitmap::objects(
            &repo.inner.shared().sub(b"objects")?,
            &db,
            hash,
            &roots.iter().copied().collect::<Vec<_>>(),
            &selection.haves.iter().copied().collect::<Vec<_>>(),
            crate::store::bitmap::Query::Transfer,
        )?
        .map(|objects| {
            objects
                .into_iter()
                .map(|(_, id)| id)
                .collect::<BTreeSet<_>>()
        })
    } else {
        None
    };
    let excluded = if walk_tree_occurrences {
        // A have can reach an object only under paths or at depths the
        // filter omitted. Walk the newer tree occurrences even if they
        // reference objects also reachable from haves.
        selection.haves.clone()
    } else if preselected.is_none() {
        have_closure(&mut reader, hash, selection.haves, cancel)?
    } else {
        BTreeSet::new()
    };
    let mut todo: Vec<_> = preselected
        .as_ref()
        .unwrap_or(&roots)
        .iter()
        .map(|&oid| (oid, 0, None::<Vec<u8>>))
        .collect();
    let mut annotated = BTreeMap::<_, Vec<_>>::new();
    for tag in tags {
        if let (Some(id), Some(target)) = (tag.id, tag.peeled) {
            annotated.entry(target.oid()).or_default().push(id.oid());
        }
    }
    let mut edges = 0;
    let mut raw = 0;
    let mut pack = HEADER.to_vec();
    pack.extend_from_slice(&[0; 4]);
    let mut writer = PackWriter::new(pack, (wire::MAX_PACK - hash.byte_len()) as u64);
    if !selection.ofs_delta {
        writer = writer.without_deltas();
    }
    while let Some((oid, depth, path)) = todo.pop() {
        cancel.check()?;
        if excluded.contains(&oid) {
            continue;
        }
        let first_visit = visited.insert(oid);
        if let Some(path) = &path {
            let shallowest = visited_paths.entry((oid, path.clone())).or_insert(u64::MAX);
            if *shallowest <= depth {
                continue;
            }
            *shallowest = depth;
        } else if !first_visit {
            continue;
        }
        let path = path.unwrap_or_default();
        if visited.len() > 262_144 {
            return Err(Error::Protocol("transfer pack exceeds object count limit"));
        }
        let object = match reader.read(oid) {
            Err(crate::store::Error::MissingObject(missing))
                if missing == oid
                    && selection.promisor_options.is_some()
                    && super::promisor::configured(&repo.inner) =>
            {
                super::promisor::fetch_missing_with(
                    &repo.inner,
                    BTreeSet::from([oid]),
                    selection.promisor_options,
                )?;
                reader.read(oid)?
            }
            result => result?,
        };
        if !roots.contains(&oid)
            && selection
                .filter
                .is_some_and(|filter| filter.omits(object.kind, object.data.len()))
        {
            continue;
        }
        raw += if first_visit { object.data.len() } else { 0 };
        if raw > wire::MAX_PACK {
            return Err(Error::Protocol("transfer pack exceeds inflated size limit"));
        }
        if preselected.as_ref().is_none_or(|set| !set.contains(&oid)) {
            let allowed = |oid, kind, depth| {
                roots.contains(&oid)
                    || !selection
                        .filter
                        .is_some_and(|filter| filter.omits_without_size(kind))
                        && (!matches!(kind, ObjectKind::Blob | ObjectKind::Tree)
                            || max_depth.is_none_or(|limit| depth < limit))
            };
            let child_depth = if object.kind == ObjectKind::Tree {
                depth + 1
            } else {
                0
            };
            if let Some(sparse) = &sparse
                && object.kind == ObjectKind::Tree
            {
                use rgit_kernel::tree::TreeMode;
                let entries = crate::inspection::decode_tree(&object.data, hash)?;
                edges += entries.len();
                for entry in entries {
                    let kind = match entry.mode {
                        TreeMode::Gitlink => continue,
                        TreeMode::Tree => ObjectKind::Tree,
                        TreeMode::File | TreeMode::Executable | TreeMode::Symlink => {
                            ObjectKind::Blob
                        }
                    };
                    if !allowed(entry.oid, kind, child_depth) {
                        continue;
                    }
                    let child = [&path[..], entry.name].concat();
                    if kind == ObjectKind::Tree {
                        let mut child = child;
                        child.push(b'/');
                        path_bytes += child.len();
                        if path_bytes > 64 * 1024 * 1024 {
                            return Err(Error::Protocol("sparse transfer exceeds tree path limit"));
                        }
                        todo.push((entry.oid, child_depth, Some(child)));
                    } else if roots.contains(&entry.oid) || sparse.includes(&child)? {
                        todo.push((entry.oid, child_depth, None));
                    }
                }
            } else {
                let links = scoped_links(hash, oid, &object, boundaries)?;
                edges += links.len();
                todo.extend(
                    links
                        .into_iter()
                        .filter(|&(oid, kind)| allowed(oid, kind, child_depth))
                        .map(|(oid, kind)| {
                            let path =
                                (walk_tree_occurrences && kind == ObjectKind::Tree).then(Vec::new);
                            (oid, child_depth, path)
                        }),
                );
            }
            if edges > 4_000_000 {
                return Err(Error::Protocol("transfer pack exceeds object link limit"));
            }
        }
        if first_visit {
            if let Some(tags) = annotated.remove(&oid) {
                todo.extend(tags.into_iter().map(|oid| (oid, 0, None)));
            }
            writer.add(oid, object)?;
        }
    }
    let (mut pack, _, entries) = writer.finish()?;
    pack[8..12].copy_from_slice(&(entries.len() as u32).to_be_bytes());
    let digest = checksum(hash, pack.as_slice())?;
    pack.extend_from_slice(digest.as_bytes());
    Ok((pack, digest, entries))
}
