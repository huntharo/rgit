use std::{
    collections::{BTreeSet, VecDeque},
    io::Write,
    path::{Path, PathBuf},
};

use rgit_kernel::{
    oid::{HashKind, ObjectKind, Oid},
    transport::{Refusal, scheme},
};

use crate::{
    ObjectId, Repository,
    store::{self, odb::ReadSession},
};

use super::{
    Cancellation, Error, Options, RemoteRef, RemoteRefs, check_configuration,
    client::Connection,
    promisor::Filter,
    quarantine::{check_store, links},
    shallow::{self, Boundaries, Depth},
    wire,
};

pub(super) enum Peer<'a> {
    Network(Box<Connection<'a>>),
    Local(Box<Repository>, &'a Cancellation),
}

pub(super) struct FetchRequest<'a> {
    pub hash: HashKind,
    pub wants: &'a BTreeSet<Oid>,
    pub previous: &'a Boundaries,
    pub depth: Depth,
    pub filter: Option<Filter>,
    pub haves: &'a BTreeSet<Oid>,
}

impl<'a> Peer<'a> {
    pub(super) fn open(
        url: &[u8],
        options: &'a Options,
        source: Option<&Repository>,
    ) -> Result<Self, Error> {
        options.cancellation.check()?;
        let Some(path) = path(url)? else {
            return Ok(Self::Network(Box::new(Connection::new(
                url, options, source,
            )?)));
        };
        if options.http_credential.is_some() || options.ssh_credential.is_some() {
            return Err(Error::Protocol(
                "network credentials supplied for a local repository",
            ));
        }
        let path = options
            .directory
            .as_deref()
            .map_or(path.clone(), |base| base.join(&path));
        let repo = Repository {
            inner: store::Repository::open_transport(&path)?,
        };
        check_configuration(&repo, false)?;
        check_store(&repo)?;
        Ok(Self::Local(Box::new(repo), &options.cancellation))
    }

    pub(super) fn cancel(&self) -> &'a Cancellation {
        match self {
            Self::Network(connection) => connection.cancel(),
            Self::Local(_, cancel) => cancel,
        }
    }

    pub(super) fn list(&mut self) -> Result<RemoteRefs, Error> {
        self.list_for_fetch(false)
    }

    pub(super) fn list_for_fetch(&mut self, filter: bool) -> Result<RemoteRefs, Error> {
        let result = match self {
            Self::Network(connection) => wire::ls_refs(connection, filter),
            Self::Local(repo, cancel) => list(repo, cancel),
        };
        self.cancel().finish(result)
    }

    pub(super) fn bundle_uris(&mut self) -> Result<Vec<Vec<u8>>, Error> {
        match self {
            Self::Network(connection) => wire::bundle_uris(connection),
            Self::Local(_, _) => Ok(Vec::new()),
        }
    }

    pub(super) fn fetch(
        &mut self,
        plan: &FetchRequest<'_>,
        tags: &[&RemoteRef],
        out: &mut impl Write,
    ) -> Result<Boundaries, Error> {
        match self {
            Self::Network(connection) => wire::fetch(connection, plan, !tags.is_empty(), out),
            Self::Local(repo, cancel) => {
                if repo.object_hash() != plan.hash {
                    return Err(Error::Protocol(
                        "remote object format differs from local repository",
                    ));
                }
                let boundaries =
                    select_boundaries(repo, plan.wants, plan.previous, plan.depth, cancel)?;
                let pack = super::push::encode_pack(
                    repo,
                    plan.wants.iter().copied(),
                    &boundaries,
                    tags,
                    super::push::PackSelection {
                        ofs_delta: true,
                        filter: plan.filter,
                        haves: plan.haves,
                        promisor_options: None,
                    },
                    cancel,
                )?;
                out.write_all(&pack)?;
                Ok(boundaries)
            }
        }
    }
}

pub(super) fn list(repo: &Repository, cancel: &Cancellation) -> Result<RemoteRefs, Error> {
    let (branch, head) = repo.inner.head_reference()?;
    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    let mut refs = vec![RemoteRef {
        name: b"HEAD".to_vec(),
        id: head.map(ObjectId::from),
        symref_target: branch,
        peeled: None,
    }];
    for reference in repo.inner.reference_names_and_ids()? {
        cancel.check()?;
        if refs.len() >= wire::MAX_REFS {
            return Err(Error::Protocol(
                "local repository exceeds advertised ref limit",
            ));
        }
        let peeled = if reference.name.starts_with(b"refs/tags/") {
            let (id, _) = reader.peel(reference.oid, None)?;
            (id != reference.oid).then(|| id.into())
        } else {
            None
        };
        refs.push(RemoteRef {
            name: reference.name,
            id: Some(reference.oid.into()),
            symref_target: None,
            peeled,
        });
    }
    Ok(RemoteRefs {
        object_format: repo.object_hash(),
        refs,
    })
}

fn select_boundaries(
    repo: &Repository,
    wants: &BTreeSet<Oid>,
    previous: &Boundaries,
    depth: Depth,
    cancel: &Cancellation,
) -> Result<Boundaries, Error> {
    let source = shallow::read(repo, repo.inner.shared())?;
    let mut next = previous.clone();
    if depth == Depth::Keep && next.is_empty() && source.is_empty() {
        return Ok(next);
    }
    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    let mut pending = VecDeque::new();
    for &id in wants {
        cancel.check()?;
        let (id, object) = reader.peel(id, None)?;
        if object.kind == ObjectKind::Commit {
            pending.push_back((id, 1u32));
        }
    }
    if depth == Depth::Complete {
        for &id in previous {
            pending.push_back((id, 1));
        }
    }
    let mut visited = BTreeSet::new();
    let mut edges = 0;
    while let Some((id, level)) = pending.pop_front() {
        cancel.check()?;
        if !visited.insert(id) {
            continue;
        }
        if visited.len() > 262_144 {
            return Err(Error::Protocol("shallow walk exceeds commit count limit"));
        }
        let commit = reader.read(id)?;
        if commit.kind != ObjectKind::Commit {
            return Err(Error::Protocol("shallow history parent is not a commit"));
        }
        let parents = crate::graph::commit_parents(&commit.data, repo.object_hash())?;
        if source.contains(&id)
            || (depth == Depth::Keep && previous.contains(&id))
            || matches!(depth, Depth::Limit(limit) if level == limit.get())
        {
            next.insert(id);
            continue;
        }
        next.remove(&id);
        edges += parents.len();
        if edges > 4_000_000 {
            return Err(Error::Protocol("shallow walk exceeds link limit"));
        }
        pending.extend(parents.into_iter().map(|parent| (parent.oid(), level + 1)));
    }
    Ok(next)
}

pub(super) fn scoped_links(
    hash: HashKind,
    oid: Oid,
    object: &store::odb::Object,
    boundaries: &Boundaries,
) -> Result<Vec<(Oid, ObjectKind)>, Error> {
    let mut edges = links(hash, object)?;
    if boundaries.contains(&oid) {
        if object.kind != ObjectKind::Commit {
            return Err(Error::Protocol("shallow boundary must name a commit"));
        }
        edges.retain(|(_, kind)| *kind != ObjectKind::Commit);
    }
    Ok(edges)
}

pub(super) fn is_helper(input: &[u8]) -> bool {
    super::ssh::scp_colon(input).is_some_and(|index| input[index..].starts_with(b"::"))
}

fn first_separator(input: &[u8]) -> Option<usize> {
    input
        .iter()
        .position(|&byte| matches!(byte, b':' | b'/' | b'\\'))
}

/// Classify before parsing or opening anything. SCP-like spellings and explicit
/// non-file schemes go through the existing network allowlist.
pub(crate) fn path(input: &[u8]) -> Result<Option<PathBuf>, Error> {
    if input.is_empty() || input.len() > 8192 || input.contains(&0) {
        return Err(Refusal::InvalidUrl.into());
    }
    if is_helper(input) {
        return Err(Refusal::RemoteHelper.into());
    }
    if let Some(file) = input.strip_prefix(b"file://") {
        let slash = file
            .iter()
            .position(|&b| b == b'/')
            .ok_or(Refusal::InvalidUrl)?;
        if !(file[..slash].is_empty() || file[..slash].eq_ignore_ascii_case(b"localhost"))
            || file[slash..].starts_with(b"//")
        {
            return Err(Refusal::InvalidUrl.into());
        }
        let decoded = percent_path(&file[slash..])?;
        #[cfg(windows)]
        let decoded = decoded
            .strip_prefix(b"/")
            .filter(|name| drive_path(name))
            .ok_or(Refusal::InvalidUrl)?;
        #[cfg(not(windows))]
        let decoded = decoded.as_slice();
        return native(decoded).map(|path| Some(path.to_owned()));
    }
    #[cfg(windows)]
    if drive_path(input) {
        return native(input).map(|path| Some(path.to_owned()));
    }
    if super::ssh::is_ssh(input) {
        super::ssh::SshTarget::parse(input)?;
        return Ok(None);
    }
    if first_separator(input).is_some_and(|index| input[index] == b':') {
        scheme(input)?;
        return Ok(None);
    }
    native(input).map(|path| Some(path.to_owned()))
}

#[cfg(windows)]
fn drive_path(input: &[u8]) -> bool {
    matches!(input, [letter, b':', b'/' | b'\\', ..] if letter.is_ascii_alphabetic())
}

fn percent_path(input: &[u8]) -> Result<Vec<u8>, Error> {
    let mut rest = input;
    let mut output = Vec::with_capacity(rest.len());
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        let decoded = match byte {
            b'%' => {
                let [high, low] = rest.first_chunk::<2>().ok_or(Refusal::InvalidUrl)?;
                let parse = |value: u8| -> Result<u8, Error> {
                    (value as char)
                        .to_digit(16)
                        .map(|digit| digit as u8)
                        .ok_or_else(|| Refusal::InvalidUrl.into())
                };
                rest = &rest[2..];
                parse(*high)? * 16 + parse(*low)?
            }
            b'?' | b'#' | b'\\' => return Err(Refusal::InvalidUrl.into()),
            other if rgit_kernel::transport::url_byte_allowed(other) => other,
            _ => return Err(Refusal::InvalidUrl.into()),
        };
        if decoded == 0 {
            return Err(Refusal::InvalidUrl.into());
        }
        output.push(decoded);
    }
    Ok(output)
}

fn native(bytes: &[u8]) -> Result<&Path, Error> {
    #[cfg(unix)]
    {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        Ok(Path::new(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(Path::new(
            std::str::from_utf8(bytes).map_err(|_| Refusal::InvalidUrl)?,
        ))
    }
}
