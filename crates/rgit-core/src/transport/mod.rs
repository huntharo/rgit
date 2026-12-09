//! In-process Smart Git transport. Only approved endpoints reach a client.

mod client;
mod push;
pub(crate) mod quarantine;
pub use push::{PushOutcome, PushRef, PushStatus, push};
pub(crate) use quarantine::links as object_links;
mod transfer;
pub use transfer::{FetchOutcome, PullPolicy, TagDifference, clone, fetch, pull};
mod wire;

use std::{
    fmt, io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use rgit_kernel::{
    oid::HashKind,
    pktline,
    transport::{self as policy, Refusal, Rewrite},
};

use crate::{ObjectId, Repository, fsx::Kind};

#[derive(Debug)]
pub enum Error {
    Refused(Refusal),
    Protocol(&'static str),
    Http(Box<ureq::Error>),
    Ssh(Box<puressh::Error>),
    Io(io::Error),
    Store(Box<crate::store::Error>),
    Repository(Box<crate::Error>),
    Framing(pktline::Error),
    HttpStatus(u16),
    Cancelled,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => write!(f, "transport capability refused ({reason:?})"),
            Self::Protocol(reason) => write!(f, "Git transport: {reason}"),
            Self::Http(error) => write!(f, "HTTP transport: {error}"),
            Self::Ssh(error) => write!(f, "SSH transport: {error}"),
            Self::Io(error) => error.fmt(f),
            Self::Store(error) => error.fmt(f),
            Self::Repository(error) => error.fmt(f),
            Self::Framing(error) => write!(f, "invalid Git pkt-line ({error:?})"),
            Self::HttpStatus(status) => write!(f, "Git server returned HTTP {status}"),
            Self::Cancelled => f.write_str("Git transport cancelled"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Http(error) => Some(error.as_ref()),
            Self::Ssh(error) => Some(error.as_ref()),
            Self::Io(error) => Some(error),
            Self::Store(error) => Some(error.as_ref()),
            Self::Repository(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<crate::Error> for Error {
    fn from(error: crate::Error) -> Self {
        Self::Repository(Box::new(error))
    }
}

impl From<crate::store::Error> for Error {
    fn from(error: crate::store::Error) -> Self {
        Self::Store(Box::new(error))
    }
}

impl From<ureq::Error> for Error {
    fn from(error: ureq::Error) -> Self {
        Self::Http(Box::new(error))
    }
}

impl From<puressh::Error> for Error {
    fn from(error: puressh::Error) -> Self {
        Self::Ssh(Box::new(error))
    }
}

impl From<pktline::Error> for Error {
    fn from(error: pktline::Error) -> Self {
        Self::Framing(error)
    }
}

impl From<Refusal> for Error {
    fn from(error: Refusal) -> Self {
        Self::Refused(error)
    }
}

#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    fn check(&self) -> Result<(), Error> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    fn finish<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        self.check()?;
        result
    }
}

/// Explicit credentials supplied by the operator. Never read from remote URLs.
pub enum HttpCredential {
    Bearer(String),
    Basic { username: String, password: String },
}

pub struct SshCredential {
    pub identity_file: PathBuf,
    pub known_hosts: PathBuf,
}

#[derive(Default)]
pub struct Options {
    pub cancellation: Cancellation,
    pub http_credential: Option<HttpCredential>,
    /// Exact HTTPS origin, including an explicit port when present in the URL.
    pub http_credential_origin: Option<String>,
    /// Explicit DER trust anchors. An empty list selects the Mozilla roots.
    pub https_roots: Vec<Vec<u8>>,
    pub ssh_credential: Option<SshCredential>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RemoteRef {
    pub name: Vec<u8>,
    pub id: Option<ObjectId>,
    pub symref_target: Option<Vec<u8>>,
    pub peeled: Option<ObjectId>,
}

#[derive(Debug)]
pub struct RemoteRefs {
    pub object_format: HashKind,
    pub refs: Vec<RemoteRef>,
}

/// Restricts reftable discovery to operations that understand its ref backend.
pub struct TransportRepository(Repository);

impl TransportRepository {
    pub fn discover(path: impl AsRef<std::path::Path>) -> Result<Self, Error> {
        let inner = crate::store::Repository::discover_transport(path.as_ref())?;
        Ok(Self(Repository { inner }))
    }
}

pub fn ls_remote(
    repository: Option<&TransportRepository>,
    remote: &[u8],
    options: &Options,
) -> Result<RemoteRefs, Error> {
    let outcome = (|| {
        let (url, _) = approve(repository.map(|repo| &repo.0), remote, false)?;
        let mut connection = client::Connection::new(&url, options)?;
        wire::ls_refs(&mut connection)
    })();
    options.cancellation.finish(outcome)
}

fn approve(
    repo: Option<&Repository>,
    remote: &[u8],
    push: bool,
) -> Result<(Vec<u8>, Option<Vec<u8>>), Error> {
    if [
        "GIT_SSH",
        "GIT_SSH_COMMAND",
        "GIT_SSH_VARIANT",
        "GIT_PROXY_COMMAND",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some())
    {
        return Err(Refusal::ExternalSsh.into());
    }
    if [
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_SSL_NO_VERIFY",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some())
    {
        return Err(Refusal::NetworkOverride.into());
    }
    let Some(repo) = repo else {
        policy::scheme(remote)?;
        return Ok((remote.to_vec(), None));
    };

    let configs = std::iter::once(repo.inner.config()).chain(repo.inner.worktree_config());
    let mut general = Vec::new();
    let mut pushing = Vec::new();
    let mut url = None;
    let mut push_url = None;
    for entry in configs.flat_map(crate::store::config::Config::entries) {
        let value = entry.value.as_deref().unwrap_or_default();
        let disabled = entry.value.is_some()
            && (value.is_empty()
                || [b"no".as_slice(), b"off", b"false", b"0"]
                    .iter()
                    .any(|v| value.eq_ignore_ascii_case(v)));
        let name = (entry.section.as_ref(), entry.name.as_slice());
        if let Some(reason) = policy::config_refusal(name.0, name.1, disabled) {
            return Err(reason.into());
        }
        if name.0 == b"remote" && entry.subsection.as_deref() == Some(remote) {
            match name.1 {
                b"url" => url = Some(value),
                b"pushurl" => push_url = Some(value),
                _ => {}
            }
        }
        if let (b"url", Some(base)) = (name.0, entry.subsection.as_deref()) {
            let rule = Rewrite {
                prefix: value,
                replacement: base,
            };
            match name.1 {
                b"insteadof" => general.push(rule),
                b"pushinsteadof" => pushing.push(rule),
                _ => {}
            }
        }
    }
    if push {
        let common = repo.common_anchor()?;
        if let Some(meta) = common.lstat(b"hooks")? {
            if meta.kind != Kind::Dir {
                return Err(Refusal::Hooks.into());
            }
            for (name, kind) in common.read_dir(b"hooks")? {
                if name == b"pre-push" && kind != Kind::Dir {
                    return Err(Refusal::Hooks.into());
                }
            }
        }
    }
    let explicit_push = push && push_url.is_some();
    let raw = if explicit_push { push_url } else { url }.unwrap_or(remote);
    if matches!(policy::scheme(raw), Err(Refusal::RemoteHelper)) {
        return Err(Refusal::RemoteHelper.into());
    }
    let mut rewritten = None;
    if push && !explicit_push {
        rewritten = policy::rewrite(raw, &pushing)?;
    }
    if rewritten.is_none() {
        rewritten = policy::rewrite(raw, &general)?;
    }
    let endpoint = rewritten.as_deref().unwrap_or(raw);
    policy::scheme(endpoint)?;
    Ok((endpoint.to_vec(), url.or(push_url).map(|_| remote.to_vec())))
}
