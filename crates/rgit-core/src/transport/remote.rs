//! Remote inspection (`remote show`) and remote HEAD maintenance (`set-head`).

use std::collections::{BTreeMap, BTreeSet};

use rgit_kernel::refname::validate_refname;

use super::{
    Error, Options, TransportRepository,
    transfer::{local_refs, tracking_specs},
};
use crate::{ObjectId, write::RefLog};

/// Remote `HEAD` as reported by `remote show`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteHead {
    NotQueried,
    Unknown,
    Branch(Vec<u8>),
}

/// The state of one remote branch relative to the local tracking refs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchState {
    /// Listed from local tracking refs without contacting the remote.
    NotQueried,
    Tracked,
    New,
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushState {
    UpToDate,
    FastForwardable,
    LocalOutOfDate,
    Create,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushLine {
    pub source: Vec<u8>,
    pub destination: Vec<u8>,
    pub forced: bool,
    /// `None` when the remote was not queried.
    pub state: Option<PushState>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullLine {
    pub local: Vec<u8>,
    pub remote: Vec<u8>,
    pub rebase: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteShow {
    pub name: Vec<u8>,
    pub fetch_urls: Vec<Vec<u8>>,
    pub push_urls: Vec<Vec<u8>>,
    pub head: RemoteHead,
    /// Display names in Git's order with their states.
    pub branches: Vec<(Vec<u8>, BranchState)>,
    pub pulls: Vec<PullLine>,
    /// `None` means Git's implicit `(matching)` rule while not queried.
    pub pushes: Option<Vec<PushLine>>,
}

/// Values of `<section>.<subsection>.<key>` in configuration order.
fn values(repo: &crate::Repository, section: &[u8], subsection: &[u8], key: &[u8]) -> Vec<Vec<u8>> {
    super::configuration(repo)
        .filter(|entry| {
            entry.section.as_ref() == section
                && entry.subsection.as_deref() == Some(subsection)
                && entry.name == key
        })
        .filter_map(|entry| entry.value.clone())
        .collect()
}

fn configured(repo: &crate::Repository, name: &[u8]) -> bool {
    super::configuration(repo).any(|entry| {
        entry.section.as_ref() == b"remote" && entry.subsection.as_deref() == Some(name)
    })
}

fn short_branch(name: &[u8]) -> &[u8] {
    name.strip_prefix(b"refs/heads/").unwrap_or(name)
}

/// Inspect a configured remote. With `query`, list the remote's refs once.
pub fn remote_show(
    repository: &TransportRepository,
    name: &[u8],
    query: bool,
    options: &Options,
) -> Result<RemoteShow, Error> {
    let repo = &repository.0;
    if !configured(repo, name) {
        return Err(Error::Protocol("no such remote"));
    }
    let fetch_urls = values(repo, b"remote", name, b"url");
    let mut push_urls = values(repo, b"remote", name, b"pushurl");
    if push_urls.is_empty() {
        push_urls.clone_from(&fetch_urls);
    }
    let prefix = super::transfer::tracking_prefix(name)?;
    let local = local_refs(repo)?;
    let specs = tracking_specs(repo, name)?;
    let advertised = if query {
        Some(super::ls_remote(Some(repository), name, options)?)
    } else {
        None
    };
    let mut head = RemoteHead::NotQueried;
    let mut branches = BTreeMap::new();
    let remote_heads: BTreeMap<Vec<u8>, ObjectId> = advertised
        .iter()
        .flat_map(|refs| &refs.refs)
        .filter(|reference| reference.name.starts_with(b"refs/heads/"))
        .filter_map(|reference| reference.id.map(|id| (reference.name.clone(), id)))
        .collect();
    if let Some(refs) = &advertised {
        head = refs
            .refs
            .iter()
            .find(|reference| reference.name == b"HEAD")
            .and_then(|reference| reference.symref_target.as_deref())
            .map_or(RemoteHead::Unknown, |target| {
                RemoteHead::Branch(short_branch(target).to_vec())
            });
        let mut present = BTreeSet::new();
        for remote in remote_heads.keys() {
            let Some(tracking) = specs.iter().find_map(|spec| spec.destination(remote)) else {
                continue;
            };
            present.insert(tracking.clone());
            let state = if local.contains_key(&tracking) {
                BranchState::Tracked
            } else {
                BranchState::New
            };
            branches.insert(short_branch(remote).to_vec(), state);
        }
        for tracking in local.keys() {
            if tracking.starts_with(&prefix)
                && tracking.as_slice() != [prefix.as_slice(), b"HEAD"].concat()
                && specs.iter().any(|spec| spec.tracks(tracking))
                && !present.contains(tracking)
            {
                branches.insert(tracking.clone(), BranchState::Stale);
            }
        }
    } else {
        // Without a query, Git maps the local tracking refs back through the
        // fetch refspecs, and names each literal refspec source.
        for spec in &specs {
            if let Some(source) = spec.literal_source() {
                branches.insert(short_branch(source).to_vec(), BranchState::NotQueried);
                continue;
            }
            for tracking in local.keys() {
                if tracking.ends_with(b"/HEAD") {
                    continue;
                }
                if let Some(source) = spec.source_of(tracking) {
                    branches.insert(short_branch(&source).to_vec(), BranchState::NotQueried);
                }
            }
        }
    }
    let mut pulls = Vec::new();
    let mut local_branches = BTreeSet::new();
    for reference in local.keys() {
        if let Some(branch) = reference.strip_prefix(b"refs/heads/") {
            local_branches.insert(branch.to_vec());
        }
    }
    let mut pull_names = BTreeSet::new();
    for entry in super::configuration(repo) {
        if entry.section.as_ref() == b"branch"
            && entry.name == b"remote"
            && entry.value.as_deref() == Some(name)
            && let Some(branch) = entry.subsection.as_deref()
        {
            pull_names.insert(branch.to_vec());
        }
    }
    for branch in pull_names {
        let Some(merge) = values(repo, b"branch", &branch, b"merge").pop() else {
            continue;
        };
        let rebase = values(repo, b"branch", &branch, b"rebase")
            .pop()
            .is_some_and(|value| {
                !matches!(
                    value.to_ascii_lowercase().as_slice(),
                    b"false" | b"no" | b"off" | b"0" | b""
                )
            });
        pulls.push(PullLine {
            local: branch,
            remote: short_branch(&merge).to_vec(),
            rebase,
        });
    }
    let push_specs: Vec<(bool, Vec<u8>, Vec<u8>)> = values(repo, b"remote", name, b"push")
        .into_iter()
        .map(|raw| {
            let (forced, spec) = match raw.strip_prefix(b"+") {
                Some(spec) => (true, spec.to_vec()),
                None => (false, raw),
            };
            match spec.iter().position(|&byte| byte == b':') {
                Some(colon) => (forced, spec[..colon].to_vec(), spec[colon + 1..].to_vec()),
                None => (forced, spec.clone(), spec),
            }
        })
        .collect();
    let pushes = if !query {
        (!push_specs.is_empty()).then(|| {
            let mut lines: Vec<_> = push_specs
                .iter()
                .map(|(forced, source, destination)| PushLine {
                    source: source.clone(),
                    destination: destination.clone(),
                    forced: *forced,
                    state: None,
                })
                .collect();
            lines.sort_by(|left, right| left.source.cmp(&right.source));
            lines
        })
    } else {
        let full = |name: &[u8]| {
            if name.starts_with(b"refs/") {
                name.to_vec()
            } else {
                [b"refs/heads/".as_slice(), name].concat()
            }
        };
        let mut candidates = Vec::new();
        if push_specs.is_empty() {
            for branch in &local_branches {
                let name = [b"refs/heads/".as_slice(), branch].concat();
                if remote_heads.contains_key(&name) {
                    candidates.push((name.clone(), name, false));
                }
            }
        } else {
            for (forced, source, destination) in &push_specs {
                let (source, destination) = (full(source), full(destination));
                match (source.strip_suffix(b"*"), destination.strip_suffix(b"*")) {
                    (Some(source), Some(destination)) => {
                        for branch in &local_branches {
                            let name = [b"refs/heads/".as_slice(), branch].concat();
                            if let Some(suffix) = name.strip_prefix(source) {
                                let target = [destination, suffix].concat();
                                candidates.push((name.clone(), target, *forced));
                            }
                        }
                    }
                    (None, None) if local.contains_key(&source) => {
                        candidates.push((source, destination, *forced));
                    }
                    _ => {}
                }
            }
        }
        let remote_all: BTreeMap<&[u8], ObjectId> = advertised
            .iter()
            .flat_map(|refs| &refs.refs)
            .filter_map(|reference| reference.id.map(|id| (reference.name.as_slice(), id)))
            .collect();
        let db = repo.inner.local_object_database()?;
        let mut lines = Vec::new();
        for (source, destination, forced) in candidates {
            let local_id = local.get(&source).copied();
            let state = match (local_id, remote_all.get(destination.as_slice()).copied()) {
                (_, None) => PushState::Create,
                (Some(left), Some(right)) if left == right => PushState::UpToDate,
                (Some(left), Some(right))
                    if super::transfer::descends(
                        &db,
                        &Default::default(),
                        right.oid(),
                        left.oid(),
                    )
                    .unwrap_or(false) =>
                {
                    PushState::FastForwardable
                }
                _ => PushState::LocalOutOfDate,
            };
            lines.push(PushLine {
                source: short_branch(&source).to_vec(),
                destination: short_branch(&destination).to_vec(),
                forced,
                state: Some(state),
            });
        }
        lines.sort_by(|left, right| left.source.cmp(&right.source));
        Some(lines)
    };
    Ok(RemoteShow {
        name: name.to_vec(),
        fetch_urls,
        push_urls,
        head,
        branches: branches.into_iter().collect(),
        pulls,
        pushes,
    })
}

/// How `remote set-head` chooses the remote HEAD.
#[derive(Clone, Copy, Debug)]
pub enum SetHead<'a> {
    Auto,
    Delete,
    Branch(&'a [u8]),
}

/// The tracking branch names `refs/remotes/<name>/HEAD` named before and after.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetHeadOutcome {
    pub previous: Option<Vec<u8>>,
    pub current: Option<Vec<u8>>,
}

/// Errors that `remote set-head` reports with Git's wording.
#[derive(Debug)]
pub enum SetHeadError {
    InvalidRef(Vec<u8>),
    UnknownRemoteHead,
}

impl std::fmt::Display for SetHeadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRef(name) => write!(f, "Not a valid ref: {}", name.escape_ascii()),
            Self::UnknownRemoteHead => f.write_str("Cannot determine remote HEAD"),
        }
    }
}

impl std::error::Error for SetHeadError {}

/// Point, refresh or delete `refs/remotes/<name>/HEAD` through the
/// repository's symbolic-ref transaction on files or reftable.
pub fn set_remote_head(
    repository: &TransportRepository,
    name: &[u8],
    action: SetHead<'_>,
    options: &Options,
) -> Result<SetHeadOutcome, Error> {
    let repo = &repository.0;
    let prefix = super::transfer::tracking_prefix(name)?;
    let head = [prefix.as_slice(), b"HEAD"].concat();
    let previous = repo.symbolic_reference(&head, false)?.map(|target| {
        target
            .strip_prefix(prefix.as_slice())
            .unwrap_or(&target)
            .to_vec()
    });
    let branch = match action {
        SetHead::Delete => {
            if previous.is_some() {
                repo.edit_symbolic_ref(&head, None, None)?;
            }
            return Ok(SetHeadOutcome {
                previous,
                current: None,
            });
        }
        SetHead::Branch(branch) => branch.to_vec(),
        SetHead::Auto => {
            let refs = super::ls_remote(Some(repository), name, options)?;
            let target = refs
                .refs
                .iter()
                .find(|reference| reference.name == b"HEAD")
                .and_then(|reference| reference.symref_target.as_deref())
                .ok_or_else(|| crate::Error::Other(Box::new(SetHeadError::UnknownRemoteHead)))?;
            short_branch(target).to_vec()
        }
    };
    let target = [prefix.as_slice(), &branch].concat();
    if validate_refname(&target).is_err() || !local_refs(repo)?.contains_key(&target) {
        return Err(crate::Error::Other(Box::new(SetHeadError::InvalidRef(target))).into());
    }
    if previous.as_deref() != Some(branch.as_slice()) {
        let log = RefLog {
            committer: super::transfer::log_identity(repo)?,
            message: b"remote set-head".to_vec(),
        };
        repo.edit_symbolic_ref(&head, Some(&target), Some(&log))?;
    }
    Ok(SetHeadOutcome {
        previous,
        current: Some(branch),
    })
}

pub(super) fn group_members(
    entries: &[&crate::store::config::Entry],
    name: &[u8],
) -> Result<Vec<Vec<u8>>, Error> {
    let mut members = Vec::new();
    for entry in entries.iter().filter(|e| {
        e.section.as_ref() == b"remotes"
            && e.subsection.is_none()
            && e.name.eq_ignore_ascii_case(name)
    }) {
        let value = entry.value.as_deref().unwrap_or_default();
        for member in value
            .split(u8::is_ascii_whitespace)
            .filter(|v| !v.is_empty())
        {
            if members.len() >= 256 {
                return Err(Error::Protocol("too many remote group members"));
            }
            members.push(member.to_vec());
        }
    }
    Ok(members)
}

/// A plain fetch also accepts a literal URL. Multi-remote invocations require
/// named remotes so a typo cannot become a filesystem path.
pub enum FetchSelection<'a> {
    Single(&'a [u8]),
    Multiple(&'a [&'a [u8]]),
    All,
    UpdateDefault,
}

pub enum FetchTargets<'a> {
    Single(&'a [u8]),
    Batch(Vec<Vec<u8>>),
}

/// Expand all groups and check protocol policy before the first transfer.
/// Only a plain single remote retains its refspec arguments.
pub fn fetch_targets<'a>(
    repo: &TransportRepository,
    selection: FetchSelection<'a>,
    options: &Options,
) -> Result<FetchTargets<'a>, Error> {
    let stack = super::config_stack(Some(&repo.0), options)?;
    let entries: Vec<_> = match &stack {
        Some(stack) => stack.iter().map(|s| &s.entry).collect(),
        None => super::configuration(&repo.0).collect(),
    };
    let mut targets = Vec::new();
    match selection {
        FetchSelection::Single(name) => {
            targets = group_members(&entries, name)?;
            if targets.is_empty() {
                return Ok(FetchTargets::Single(name));
            }
        }
        FetchSelection::Multiple(names) => {
            for name in names {
                let group = group_members(&entries, name)?;
                if group.is_empty() {
                    targets.push(name.to_vec());
                } else {
                    targets.extend(group);
                }
                if targets.len() > 256 {
                    return Err(Error::Protocol("too many fetch targets"));
                }
            }
        }
        FetchSelection::UpdateDefault | FetchSelection::All => {
            if matches!(selection, FetchSelection::UpdateDefault) {
                targets = group_members(&entries, b"default")?;
            }
            if targets.is_empty() {
                let mut seen = BTreeSet::new();
                let mut skipped = BTreeMap::new();
                for &entry in &entries {
                    let Some(name) = entry.subsection.as_deref() else {
                        continue;
                    };
                    if entry.section.as_ref() != b"remote" {
                        continue;
                    }
                    match entry.name.as_slice() {
                        b"url" if seen.insert(name) => targets.push(name.to_vec()),
                        b"skipdefaultupdate" | b"skipfetchall" => {
                            skipped.insert(name, crate::store::config::boolean(entry)?);
                        }
                        _ => {}
                    }
                }
                targets.retain(|name| skipped.get(name.as_slice()) != Some(&true));
            }
        }
    }
    for name in &targets {
        if !entries.iter().any(|e| {
            e.section.as_ref() == b"remote"
                && e.name == b"url"
                && e.subsection.as_deref() == Some(name)
        }) {
            return Err(Error::Protocol("no such remote or remote group"));
        }
        super::approve(Some(&repo.0), name, super::SshService::Upload, options)?;
        tracking_specs(&repo.0, name)?;
    }
    Ok(FetchTargets::Batch(targets))
}
