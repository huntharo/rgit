use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::Path,
};

use rgit_kernel::{oid::HashKind, refname::validate_refname};

use crate::{
    ObjectId, Repository,
    fsx::{Anchor, Root},
    write::{
        self, InitOptions, LocalRepository, LockFile, ObjectFormat, RefExpectation, RefUpdate,
        ResetMode,
    },
};

use super::{
    Error, Options, RemoteRef, RemoteRefs, approve,
    client::Connection,
    quarantine::{PrivateDir, Quarantine, preflight},
    wire,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagDifference {
    pub name: Vec<u8>,
    pub local: Option<ObjectId>,
    pub remote: Option<ObjectId>,
}

#[derive(Debug)]
pub struct FetchOutcome {
    pub updated: Vec<Vec<u8>>,
    pub tags: Vec<TagDifference>,
}

pub fn fetch(
    repo: &super::TransportRepository,
    remote: &[u8],
    options: &Options,
) -> Result<FetchOutcome, Error> {
    fetch_with_heads(repo, remote, options, None).map(|(outcome, _)| outcome)
}

fn fetch_with_heads(
    repo: &super::TransportRepository,
    remote: &[u8],
    options: &Options,
    branch: Option<&[u8]>,
) -> Result<(FetchOutcome, Option<ObjectId>), Error> {
    let repo = &repo.0;
    let (url, remote_name) = approve(Some(repo), remote, false)?;
    let root = preflight(repo)?;
    let local = local_refs(repo)?;
    let tracking = tracking_prefix(remote_name.as_deref().unwrap_or(b"origin"))?;
    let mut connection = Connection::new(&url, options)?;
    let announced = options
        .cancellation
        .finish(wire::ls_refs(&mut connection))?;
    let mut refs = Vec::new();
    let mut updates = BTreeMap::new();
    if announced.object_format != repo.object_hash() {
        return Err(Error::Protocol(
            "remote object format differs from local repository",
        ));
    }
    let mut integration_target = None;
    for reference in &announced.refs {
        let Some(new) = reference.id else {
            continue;
        };
        let name = if let Some(short) = reference.name.strip_prefix(b"refs/heads/") {
            if Some(short) == branch {
                integration_target = Some(new);
            }
            [&tracking[..], short].concat()
        } else if reference.name.starts_with(b"refs/tags/") && !local.contains_key(&reference.name)
        {
            reference.name.clone()
        } else {
            continue;
        };
        let old = local.get(&name).copied();
        if old != Some(new) {
            refs.push(reference);
            updates.insert(
                name.clone(),
                RefUpdate {
                    name,
                    new,
                    expected: expectation(old),
                    log: None,
                },
            );
        }
    }
    if branch.is_some() && integration_target.is_none() {
        return Err(Error::Protocol("remote branch not advertised"));
    }
    let tags = tag_differences(&local, &announced.refs);
    let updates: Vec<_> = updates.into_values().collect();
    receive(repo, &mut connection, &root, &announced, &refs, &updates)?;
    Ok((
        FetchOutcome {
            updated: updates.into_iter().map(|update| update.name).collect(),
            tags,
        },
        integration_target,
    ))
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
    use crate::write::MergePolicy;

    repo.0.preflight_integration(request)?;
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
    let (_, target) = fetch_with_heads(repo, remote, options, Some(short))?;
    let target = target
        .ok_or(Error::Protocol("remote branch not advertised"))?
        .to_string();
    let result = match policy {
        PullPolicy::FastForwardOnly => {
            repo.0
                .merge(target.as_bytes(), MergePolicy::FastForwardOnly, request)
        }
        PullPolicy::Merge => repo
            .0
            .merge(target.as_bytes(), MergePolicy::FastForward, request),
        PullPolicy::Rebase => repo.0.rebase(target.as_bytes(), None, request),
    };
    Ok(result?)
}

pub fn clone(
    remote: &[u8],
    destination: &Path,
    bare: bool,
    checkout: bool,
    options: &Options,
) -> Result<Repository, Error> {
    let (url, _) = approve(None, remote, false)?;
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

    let mut connection = Connection::new(&url, options)?;
    let announced = options
        .cancellation
        .finish(wire::ls_refs(&mut connection))?;
    let head = announced
        .refs
        .iter()
        .find(|reference| reference.name == b"HEAD");
    let branch = head.and_then(|reference| reference.symref_target.as_deref());
    let initial = if let Some(branch) = branch {
        branch
            .strip_prefix(b"refs/heads/")
            .ok_or(Error::Protocol("remote HEAD has no branch target"))?
    } else {
        b"master"
    };
    if let (Some(branch), Some(head)) = (branch, head)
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
    let temporary = PrivateDir::new(&parent, ".rgit-clone-")?;
    let path = temporary.path()?;
    let repo = write::init(
        &path,
        &InitOptions {
            object_format: match announced.object_format {
                HashKind::Sha1 => ObjectFormat::Sha1,
                HashKind::Sha256 => ObjectFormat::Sha256,
            },
            bare,
            initial_branch: initial.to_vec(),
        },
    )?;
    let root = preflight(&repo)?;
    let mut refs = Vec::new();
    let mut updates = BTreeMap::new();
    let tracking = tracking_prefix(b"origin")?;
    for reference in &announced.refs {
        let Some(new) = reference.id else {
            continue;
        };
        if let Some(short) = reference.name.strip_prefix(b"refs/heads/") {
            if !bare {
                let name = [&tracking[..], short].concat();
                updates.insert(name.clone(), new);
            }
            if bare || branch == Some(reference.name.as_slice()) {
                updates.insert(reference.name.clone(), new);
            }
            refs.push(reference);
        } else if reference.name.starts_with(b"refs/tags/") {
            updates.insert(reference.name.clone(), new);
            refs.push(reference);
        } else if reference.name == b"HEAD" {
            refs.push(reference);
        }
    }
    let updates = updates
        .into_iter()
        .map(|(name, new)| RefUpdate {
            name,
            new,
            expected: RefExpectation::MustNotExist,
            log: None,
        })
        .collect::<Vec<_>>();
    receive(&repo, &mut connection, &root, &announced, &refs, &updates)?;
    let git = repo.git_dir_anchor()?;
    if branch.is_none()
        && let Some(head) = head.and_then(|reference| reference.id)
    {
        let mut lock = LockFile::acquire_at(&git, b"HEAD")?;
        lock.write_all(format!("{head}\n").as_bytes())?;
        lock.commit()?;
    }
    if checkout
        && !bare
        && let Some(head) = head.and_then(|reference| reference.id)
    {
        LocalRepository::discover(&path)?.reset(ResetMode::Hard, head.to_string().as_bytes())?;
    }
    let (mut config, _) = git.open_read(b"config")?;
    let mut contents = Vec::new();
    config.read_to_end(&mut contents)?;
    contents.extend_from_slice(b"\n[remote \"origin\"]\n\turl = \"");
    contents.extend_from_slice(&url);
    contents.extend_from_slice(b"\"\n");
    if !bare {
        contents.extend_from_slice(b"\tfetch = +refs/heads/*:refs/remotes/origin/*\n");
    }
    let mut config = LockFile::acquire_at(&git, b"config")?;
    config.write_all(&contents)?;
    config.commit()?;
    options.cancellation.check()?;
    write::failpoint("transport.clone-before-publish")?;
    drop((root, git, repo));
    temporary.publish(name)?;
    Repository::discover(destination).map_err(Error::from)
}

fn receive(
    repo: &Repository,
    connection: &mut Connection<'_>,
    root: &Anchor,
    announced: &RemoteRefs,
    refs: &[&RemoteRef],
    updates: &[RefUpdate],
) -> Result<(), Error> {
    if refs.is_empty() {
        return Ok(());
    }
    let cancel = connection.cancel();
    let wants = refs
        .iter()
        .filter_map(|reference| reference.id.map(ObjectId::oid))
        .collect();
    let quarantine = Quarantine::new(root)?;
    let mut file = quarantine.create_pack()?;
    let streamed = wire::fetch(connection, announced.object_format, &wants, &mut file);
    cancel.finish(streamed)?;
    file.sync_all()?;
    drop(file);
    let pack = cancel.finish(quarantine.validate(announced.object_format, refs, cancel))?;
    if updates.is_empty() {
        cancel.check()?;
        return quarantine.install(pack);
    }
    repo.publish_transport_refs(updates, || {
        cancel.check()?;
        quarantine.install(pack)
    })
}

pub(super) fn tracking_prefix(remote: &[u8]) -> Result<Vec<u8>, Error> {
    let prefix = [b"refs/remotes/", remote, b"/"].concat();
    validate_refname(&[&prefix[..], b"HEAD"].concat()).map_err(crate::Error::from)?;
    Ok(prefix)
}

pub(super) fn local_refs(repo: &Repository) -> Result<BTreeMap<Vec<u8>, ObjectId>, Error> {
    Ok(repo
        .inner
        .references()?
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
