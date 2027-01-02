//! Smart Git transport. Only approved endpoints reach a client.

#[cfg(test)]
mod boundary_policy_matrix_audit;
mod bundle_uri;
mod client;
mod h2;
pub use client::{
    HttpCongestionControl, HttpTransportWork, HttpTransportWorkCounters, apply_tcp_congestion,
    current_tcp_congestion, http_transport_work_counters, measure_http_transport_work,
    reset_http_transport_work_counters, tls_initializations,
};
pub use h2::{http1_alpn_fallbacks, http2_connections_opened, http2_streams_opened};
mod credential;
mod daemon;
mod fetch_pack;
#[cfg(unix)]
pub use credential::cache as credential_cache;
pub use credential::plumbing::{Credential, credential, credential_store};
pub use credential::{CREDENTIAL_LIMIT, CredentialOperation, CredentialRunner};
pub use fetch_pack::{
    FetchPackOptions, FetchPackOutcome, KeepMode, ServerTransferWorkCounters, fetch_pack,
    parse_pktline_refs, reset_server_transfer_work_counters, server_transfer_work_counters,
};
mod local;
pub(crate) mod local_clone;
pub(crate) mod promisor;
mod push;
mod remote;
mod server_info;
pub use remote::{
    BranchState, FetchSelection, FetchTargets, PullLine, PushLine, PushState, RemoteHead,
    RemoteShow, SetHead, SetHeadError, SetHeadOutcome, fetch_targets, remote_show, set_remote_head,
};
pub use server_info::update_server_info;
pub(crate) mod quarantine;
#[doc(hidden)]
pub use quarantine::{ValidationCounters, reset_validation_counters, validation_counters};
pub mod server;
mod shallow;
#[doc(hidden)]
pub use push::{HaveClosureCounters, have_closure_counters, reset_have_closure_counters};
pub use push::{
    Lease, PushOptions, PushOutcome, PushRef, PushStatus, PushSubmodules, push, push_group,
    push_with,
};
pub(crate) use quarantine::links as object_links;
pub use shallow::ShallowCut;
mod transfer;
pub(crate) fn approve_submodule_remote(
    repo: &Repository,
    url: &[u8],
    add: Option<&Options>,
) -> Result<(), Error> {
    match add {
        Some(options) => approve_submodule_clone(repo, url, options).map(drop),
        None => approve(Some(repo), url, SshService::Upload, &Options::default()).map(drop),
    }
}
pub(crate) use local::path as submodule_remote_path;
pub use transfer::{
    CloneMode, CloneOptions, CloneReference, FetchChange, FetchChangeKind, FetchHeadEntry,
    FetchOptions, FetchOutcome, PullChecks, PullPolicy, PullSettings, TagDifference, clone,
    clone_with, clone_with_mode, fetch, fetch_with, format_fetch_head, prune, prune_with_preview,
    pull, pull_checked, pull_with_hooks, pull_with_settings, remote_names,
};
pub(crate) use transfer::{ModuleSelection, clone_submodule, fetch_submodule, prefetch};
mod ssh;
mod wire;
pub use rgit_kernel::ssh_argv::Variant as SshVariant;
pub use ssh::{SshConfig, SshRunner, SshService, SshSession, SshSettings, SshTarget};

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
    Rejected(&'static str),
    InvalidFilter,
    InvalidSparseFilter(Box<crate::Error>),
    FilterUnsupported,
    PromisorUnavailable,
    InvalidBundleUri,
    BundleChanged,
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
            Self::Protocol(reason) | Self::Rejected(reason) => write!(f, "Git transport: {reason}"),
            Self::InvalidFilter => f.write_str("unsupported or malformed partial clone filter"),
            Self::InvalidSparseFilter(error) => error.fmt(f),
            Self::FilterUnsupported => f.write_str("remote does not advertise Git v2 fetch filter"),
            Self::PromisorUnavailable => {
                f.write_str("no configured promisor transport is available")
            }
            Self::InvalidBundleUri => f.write_str("invalid or prohibited bundle URI"),
            Self::BundleChanged => {
                f.write_str("bundle representation changed during range download")
            }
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
            Self::Repository(error) | Self::InvalidSparseFilter(error) => Some(error.as_ref()),
            Self::Refused(_)
            | Self::Protocol(_)
            | Self::Rejected(_)
            | Self::InvalidFilter
            | Self::FilterUnsupported
            | Self::PromisorUnavailable
            | Self::InvalidBundleUri
            | Self::Framing(_)
            | Self::BundleChanged
            | Self::HttpStatus(_)
            | Self::Cancelled => None,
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

pub use promisor::with_promisor_options;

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
    /// Recurse into active checkouts during fetch or pull.
    pub recurse_submodules: bool,
    pub cancellation: Cancellation,
    /// Ordered options sent to the remote service.
    pub server_options: Vec<Vec<u8>>,
    /// Opt in to the remote's Git v2 bundle-uri advertisement.
    pub bundle_uri: Option<bool>,
    /// Cap the total bundle scratch bytes below the built-in ceiling.
    pub bundle_max_bytes: Option<std::num::NonZeroU64>,
    pub http_credential: Option<HttpCredential>,
    /// Base directory for relative local transport paths.
    pub directory: Option<PathBuf>,
    /// Exact HTTPS origin, including an explicit port when present in the URL.
    pub http_credential_origin: Option<String>,
    /// Explicit DER trust anchors. An empty list uses the platform trust store.
    pub https_roots: Vec<Vec<u8>>,
    /// Optional explicit client-socket TCP congestion control policy for Smart HTTP(S).
    /// When `None`, `rgit.httpCongestionControl` governs (default `auto`).
    pub http_congestion_control: Option<HttpCongestionControl>,
    /// Operator-selected remote SSH services, never local programs.
    pub upload_pack: Option<Vec<u8>>,
    pub receive_pack: Option<Vec<u8>>,
    pub ssh_credential: Option<SshCredential>,
    pub ssh_runner: Option<Box<dyn SshRunner>>,
    pub credential_runner: Option<Box<dyn CredentialRunner>>,
    /// Enables the operator config stack in place of repository-only settings.
    pub config_overrides: Option<Vec<std::ffi::OsString>>,
    pub pre_push: Option<Box<dyn PrePush>>,
    pub skip_pre_push: bool,
    pub pull_log: Option<usize>,
    /// Record a single explicitly fetched branch as the current branch's upstream.
    pub set_upstream: bool,
    /// Ignore opportunistic configured tracking destinations (--refmap=).
    pub explicit_tracking_only: bool,
    /// Refuse any fetch requiring more than one ref publication.
    pub atomic_fetch: bool,
    /// Reflog message prefix for fetched refs, such as `fetch origin`.
    pub reflog_action: Option<Vec<u8>>,
}

pub trait PrePush: Send + Sync {
    fn run(&self, repo: &Repository, name: &[u8], url: &[u8], input: &[u8]) -> Result<(), Error>;
}

fn config_stack(
    repo: Option<&Repository>,
    options: &Options,
) -> Result<Option<Vec<crate::store::config_stack::Setting>>, Error> {
    let Some(overrides) = &options.config_overrides else {
        return Ok(None);
    };
    let dir = options
        .directory
        .as_deref()
        .unwrap_or_else(|| std::path::Path::new("."));
    Ok(Some(crate::store::config_stack::load(
        dir,
        repo.map(|repo| &repo.inner),
        None,
        true,
        overrides,
    )?))
}

fn protocol_parameter(
    repo: Option<&Repository>,
    options: &Options,
) -> Result<Option<&'static str>, Error> {
    let stack = config_stack(repo, options)?;
    protocol_parameter_from_stack(repo, stack.as_deref())
}

fn protocol_parameter_from_stack(
    repo: Option<&Repository>,
    stack: Option<&[crate::store::config_stack::Setting]>,
) -> Result<Option<&'static str>, Error> {
    let entry = match stack {
        Some(entries) => entries.iter().rev().map(|s| &s.entry).find(|e| {
            e.section.as_ref() == b"protocol" && e.subsection.is_none() && e.name == b"version"
        }),
        None => repo.and_then(|repo| repo.config_entry("protocol.version").map(|(_, e)| e)),
    };
    match entry.map(|e| e.value.as_deref().unwrap_or_default()) {
        None | Some(b"2") => Ok(Some("version=2")),
        Some(b"1") => Ok(Some("version=1")),
        Some(b"0") => Ok(None),
        _ => Err(Error::Protocol("unsupported protocol.version")),
    }
}

fn http_congestion_control(
    repo: Option<&Repository>,
    options: &Options,
    stack: Option<&[crate::store::config_stack::Setting]>,
) -> Result<HttpCongestionControl, Error> {
    if let Some(explicit) = &options.http_congestion_control {
        return Ok(explicit.clone());
    }
    if let Some(entries) = stack {
        if let Some(entry) = entries.iter().rev().map(|s| &s.entry).find(|e| {
            e.section.as_ref() == b"rgit"
                && e.subsection.is_none()
                && e.name == b"httpcongestioncontrol"
        }) {
            return HttpCongestionControl::parse_entry(entry);
        }
        return Ok(HttpCongestionControl::Auto);
    }
    if let Some(overrides) = crate::config_overrides()
        && let Some(entry) = overrides.get(b"rgit", None, b"httpcongestioncontrol")
    {
        return HttpCongestionControl::parse_entry(entry);
    }
    if let Some((_, entry)) = repo.and_then(|repo| repo.config_entry("rgit.httpcongestioncontrol"))
    {
        return HttpCongestionControl::parse_entry(entry);
    }
    Ok(HttpCongestionControl::Auto)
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

impl Options {
    fn for_module(&self, worktree: PathBuf) -> Self {
        Self {
            directory: Some(worktree),
            cancellation: self.cancellation.clone(),
            config_overrides: self.config_overrides.clone(),
            https_roots: self.https_roots.clone(),
            http_congestion_control: self.http_congestion_control.clone(),
            ..Self::default()
        }
    }
}

impl TransportRepository {
    /// Fast-forward-only integration writes a reflog but never creates a commit.
    pub fn reflog_identity(&self) -> Result<crate::write::Signature, Error> {
        transfer::log_identity(&self.0)
    }

    /// Fetch and ls-remote follow the current branch, then a sole remote,
    /// falling back to origin if no unique preference exists.
    pub fn default_remote(&self, options: &Options) -> Result<Vec<u8>, Error> {
        let (head, _) = self.0.inner.head_reference()?;
        let branch = head
            .as_deref()
            .and_then(|name| name.strip_prefix(b"refs/heads/"));
        let settings = config_stack(Some(&self.0), options)?;
        let entries: Vec<_> = match &settings {
            Some(stack) => stack.iter().map(|s| &s.entry).collect(),
            None => configuration(&self.0).collect(),
        };
        let mut selected = None;
        let mut remotes = std::collections::BTreeSet::new();
        for entry in entries {
            let Some(name) = entry.subsection.as_deref() else {
                continue;
            };
            match (entry.section.as_ref(), entry.name.as_slice()) {
                (b"branch", b"remote") if Some(name) == branch => selected = entry.value.as_deref(),
                (b"remote", b"url") => {
                    remotes.insert(name);
                }
                _ => {}
            }
        }
        if selected.is_none() && remotes.len() == 1 {
            selected = remotes.pop_first();
        }
        Ok(selected.unwrap_or(b"origin").to_vec())
    }

    pub fn discover(path: impl AsRef<std::path::Path>) -> Result<Self, Error> {
        let inner = crate::store::Repository::discover_transport(path.as_ref())?;
        Ok(Self(Repository { inner }))
    }
}

/// Infer a destination name from a local path or an approved network URL.
pub fn clone_name(remote: &[u8], bare: bool) -> Result<std::ffi::OsString, Error> {
    clone_name_at(std::path::Path::new("."), remote, bare)
}

/// Resolve relative bundle names against the same directory as the transport.
pub fn clone_name_at(
    directory: &std::path::Path,
    remote: &[u8],
    bare: bool,
) -> Result<std::ffi::OsString, Error> {
    let mut bundle = false;
    let name = if let Some(path) = local::path(remote)? {
        let path = if path.file_name() == Some(std::ffi::OsStr::new(".git")) {
            path.parent().unwrap_or(&path)
        } else {
            &path
        };
        if !remote.starts_with(b"file:") && path.extension() == Some(std::ffi::OsStr::new("bundle"))
        {
            use crate::fsx::{Anchor, Kind, Root};
            let full = std::path::absolute(directory.join(path))?;
            if let (Some(parent), Some(leaf)) = (full.parent(), full.file_name()) {
                bundle = Anchor::open(parent, Root::Worktree)?
                    .lstat(leaf.as_encoded_bytes())?
                    .is_some_and(|meta| matches!(meta.kind, Kind::File { .. }));
            }
        }
        path.file_name()
            .ok_or(Error::Protocol(
                "clone requires a destination for this path",
            ))?
            .as_encoded_bytes()
            .to_vec()
    } else if ssh::is_ssh(remote) {
        ssh::SshTarget::parse(remote)?.clone_stem()
    } else {
        let remote = remote.strip_suffix(b"/").unwrap_or(remote);
        remote
            .rsplit(|&byte| byte == b'/')
            .next()
            .unwrap_or_default()
            .to_vec()
    };
    let suffix = if bundle {
        b".bundle".as_slice()
    } else {
        b".git"
    };
    let stem = name.strip_suffix(suffix).unwrap_or(&name);
    if stem.is_empty() || matches!(stem, b"." | b"..") {
        return Err(Error::Protocol("clone requires an explicit destination"));
    }
    let name = if bare {
        [stem, b".git"].concat()
    } else {
        stem.to_vec()
    };
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(std::ffi::OsString::from_vec(name))
    }
    #[cfg(not(unix))]
    {
        Ok(String::from_utf8(name)
            .map_err(|_| Refusal::InvalidUrl)?
            .into())
    }
}

/// `ls-remote` pattern matching: a pattern matches a whole trailing run of
/// path components, with `*`, `?` and brackets crossing slashes.
pub fn ref_pattern_matches(pattern: &[u8], name: &[u8]) -> bool {
    let pattern = [b"*/".as_slice(), pattern].concat();
    let name = [b"/".as_slice(), name].concat();
    crate::store::glob::wild(&pattern, &name, false, false)
}

/// The URL a remote name resolves to after one `insteadOf` rewrite, without
/// approving or contacting it. Unconfigured names are returned unchanged.
pub fn remote_url(
    repository: Option<&TransportRepository>,
    remote: &[u8],
    options: &Options,
) -> Result<Vec<u8>, Error> {
    let repo = repository.map(|repo| &repo.0);
    let stack = config_stack(repo, options)?;
    let entries: Vec<_> = match &stack {
        Some(stack) => stack.iter().map(|setting| &setting.entry).collect(),
        None => repo.into_iter().flat_map(configuration).collect(),
    };
    let mut url = None;
    let mut rules = Vec::new();
    for entry in &entries {
        let value = entry.value.as_deref().unwrap_or_default();
        match (
            entry.section.as_ref(),
            entry.subsection.as_deref(),
            entry.name.as_slice(),
        ) {
            (b"remote", Some(name), b"url") if name == remote && url.is_none() => {
                url = Some(value);
            }
            (b"url", Some(base), b"insteadof") => rules.push(Rewrite {
                prefix: value,
                replacement: base,
            }),
            _ => {}
        }
    }
    let raw = url.unwrap_or(remote);
    Ok(policy::rewrite(raw, &rules)?.unwrap_or_else(|| raw.to_vec()))
}

/// Resolve full object IDs at an approved local peer without importing
/// its objects or running an upload-pack process.
pub fn remote_object_info(
    source: &Repository,
    remote: &[u8],
    ids: &[crate::ObjectId],
    options: &Options,
) -> Result<Vec<Option<crate::ObjectInfo>>, Error> {
    let Approved {
        url, executable, ..
    } = approve(Some(source), remote, SshService::Upload, options)?;
    let stack = config_stack(Some(source), options)?;
    let version = match &stack {
        Some(settings) => settings
            .iter()
            .rev()
            .map(|s| &s.entry)
            .find(|e| {
                e.section.as_ref() == b"protocol" && e.subsection.is_none() && e.name == b"version"
            })
            .and_then(|e| e.value.as_deref()),
        None => source.config_value("protocol.version"),
    };
    if version.is_some_and(|value| value != b"2") {
        return Err(Error::Protocol("object-info requires protocol v2"));
    }
    if local::path(&url)?.is_none() {
        return Err(Error::Protocol("network object-info is unsupported"));
    }
    let local::Peer::Local(repo, cancel) =
        local::Peer::open(&url, executable, options, Some(source))?
    else {
        return Err(Error::Protocol("expected a local object-info peer"));
    };
    if repo.config_bool("transfer.advertiseobjectinfo")? != Some(true) {
        return Err(Error::Protocol(
            "object-info capability is not enabled on the server",
        ));
    }
    // The peer answers from its own store. Looking up a missing ID must
    // never trigger another transport request at a partial clone.
    let db = repo.inner.local_object_database()?;
    let mut reader = crate::store::odb::ReadSession::new(&db);
    ids.iter()
        .map(|&id| {
            cancel.check()?;
            if id.kind() != repo.object_hash() {
                return Err(Error::Protocol("object-info hash mismatch"));
            }
            match reader.read(id.oid()) {
                Ok(object) => Ok(Some(crate::ObjectInfo {
                    kind: object.kind.into(),
                    size: object.data.len() as u64,
                })),
                Err(crate::store::Error::MissingObject(_)) => Ok(None),
                Err(error) => Err(error.into()),
            }
        })
        .collect()
}

pub fn ls_remote(
    repository: Option<&TransportRepository>,
    remote: &[u8],
    options: &Options,
) -> Result<RemoteRefs, Error> {
    let outcome = (|| {
        let repo = repository.map(|repo| &repo.0);
        let Approved {
            url, executable, ..
        } = approve(repo, remote, SshService::Upload, options)?;
        local::Peer::open(&url, executable, options, repo)?.list()
    })();
    options.cancellation.finish(outcome)
}

struct Approved {
    url: Vec<u8>,
    named: Option<Vec<u8>>,
    executable: Option<Vec<u8>>,
}

fn pack_setting(entry: &crate::store::config::Entry) -> bool {
    entry.section.as_ref() == b"remote"
        && entry.subsection.is_some()
        && matches!(entry.name.as_slice(), b"uploadpack" | b"receivepack")
}

fn validate_server_options(values: &[Vec<u8>]) -> Result<(), Error> {
    if values.len() > 256
        || values.iter().any(|option| {
            option.len() > 4096
                || !option
                    .iter()
                    .copied()
                    .all(rgit_kernel::transport::server_option_byte)
        })
    {
        return Err(Error::Protocol("invalid Git server option"));
    }
    Ok(())
}

fn approve(
    repo: Option<&Repository>,
    remote: &[u8],
    service: SshService,
    options: &Options,
) -> Result<Approved, Error> {
    approve_all_with(repo, remote, service, options, Approval::Standard)?
        .into_iter()
        .next()
        .ok_or(Error::Protocol("missing transport endpoint"))
}

fn approve_fetch_pack(
    repo: Option<&Repository>,
    remote: &[u8],
    options: &Options,
) -> Result<Approved, Error> {
    approve_all_with(
        repo,
        remote,
        SshService::Upload,
        options,
        Approval::FetchPack,
    )?
    .into_iter()
    .next()
    .ok_or(Error::Protocol("missing transport endpoint"))
}

fn approve_all(
    repo: Option<&Repository>,
    remote: &[u8],
    service: SshService,
    options: &Options,
) -> Result<Vec<Approved>, Error> {
    approve_all_with(repo, remote, service, options, Approval::Standard)
}

// Use the same protected configuration at add preflight and at the actual
// clone. Check the final endpoint after remote lookup and URL rewriting.
fn approve_submodule_clone(
    repo: &Repository,
    url: &[u8],
    options: &Options,
) -> Result<Approved, Error> {
    let approved = approve_all_with(
        Some(repo),
        url,
        SshService::Upload,
        options,
        Approval::SubmoduleClone,
    )?
    .into_iter()
    .next()
    .ok_or(Error::Protocol("missing transport endpoint"))?;
    submodule_protocol(repo, &approved.url, options)?;
    Ok(approved)
}

#[derive(Clone, Copy)]
enum Approval {
    Standard,
    FetchPack,
    SubmoduleClone,
}

fn is_default_upload_pack_identity(value: &[u8]) -> bool {
    matches!(
        value,
        b"git-upload-pack" | b"rgit-upload-pack" | b"git upload-pack" | b"rgit upload-pack"
    )
}

fn approve_all_with(
    repo: Option<&Repository>,
    remote: &[u8],
    service: SshService,
    options: &Options,
    approval: Approval,
) -> Result<Vec<Approved>, Error> {
    let push = service == SshService::Receive;
    validate_server_options(&options.server_options)?;
    let mut stack = config_stack(repo, options)?;
    if matches!(approval, Approval::SubmoduleClone)
        && let Some(settings) = &mut stack
    {
        // An unprotected local file grant cannot authorize a child clone.
        // Ignore it instead of rejecting an independent protected grant
        // as a network override. Keep local restrictions and all other
        // transport checks, including the default denial for file URLs.
        settings.retain(|setting| {
            let entry = &setting.entry;
            setting.protected()
                || entry.section.as_ref() != b"protocol"
                || entry.subsection.as_deref() != Some(b"file")
                || entry.name != b"allow"
                || entry.value.as_deref() != Some(b"always")
        });
    }
    let entries: Vec<_> = match &stack {
        Some(stack) => stack.iter().map(|setting| &setting.entry).collect(),
        None => repo.into_iter().flat_map(configuration).collect(),
    };
    let mut general = Vec::new();
    let mut pushing = Vec::new();
    let mut urls = Vec::new();
    let mut push_urls = Vec::new();
    for &entry in &entries {
        let value = entry.value.as_deref().unwrap_or_default();
        let name = (entry.section.as_ref(), entry.name.as_slice());
        if name.0 == b"remote" && entry.subsection.as_deref() == Some(remote) {
            match name.1 {
                b"url" if push || urls.is_empty() => urls.push(value),
                b"pushurl" => push_urls.push(value),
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
    if push
        && !options.skip_pre_push
        && options.pre_push.is_none()
        && let Some(repo) = repo
    {
        check_hooks(repo, &[b"pre-push"])?;
    }
    let named = !urls.is_empty() || !push_urls.is_empty();
    let explicit_push = push && !push_urls.is_empty();
    if explicit_push {
        urls = push_urls;
    } else if urls.is_empty() {
        urls.push(remote);
    }
    if urls.len() > 256 {
        return Err(Error::Protocol("too many push URLs"));
    }
    // Validate every destination before the first connection or write.
    urls.into_iter()
        .map(|raw| {
            if local::is_helper(raw) {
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
            let class = protocol_class(endpoint)?;
            let external_ssh = check_environment(class, options)?;
            check_protocol(&entries, endpoint, class, push)?;
            if matches!(class, Some(policy::Scheme::Http | policy::Scheme::Https)) {
                http_congestion_control(repo, options, stack.as_deref())?;
            }
            let named = named.then(|| remote.to_vec());
            let (explicit, key): (_, &[u8]) = match service {
                SshService::Upload => (options.upload_pack.as_ref(), b"uploadpack"),
                SshService::Receive => (options.receive_pack.as_ref(), b"receivepack"),
                SshService::Archive => (None, b""),
            };
            let mut executable = explicit.cloned();
            if executable.is_none()
                && named.is_some()
                && !key.is_empty()
                && let Some(index) = entries.iter().rposition(|entry| {
                    pack_setting(entry)
                        && entry.subsection.as_deref() == Some(remote)
                        && entry.name == key
                })
            {
                let protected = stack
                    .as_ref()
                    .is_some_and(|settings| settings[index].protected());
                if !protected {
                    let safe = crate::store::config_stack::safe_directories(
                        stack.as_deref().unwrap_or_default(),
                    )?;
                    if !repo
                        .ok_or(Refusal::UntrustedRepository)?
                        .execution_trusted(&safe)?
                    {
                        return Err(Refusal::UntrustedRepository.into());
                    }
                }
                executable = Some(entries[index].value.clone().unwrap_or_default());
            }
            if executable.is_some() && class != Some(policy::Scheme::Ssh) {
                if matches!(approval, Approval::FetchPack)
                    && service == SshService::Upload
                    && executable
                        .as_deref()
                        .is_some_and(is_default_upload_pack_identity)
                {
                    executable = None;
                } else {
                    return Err(Error::Protocol(
                        "remote pack executable overrides require SSH",
                    ));
                }
            }
            if let Some(stack) = &stack {
                let credential = options.credential_runner.is_some()
                    && matches!(
                        policy::scheme(endpoint),
                        Ok(policy::Scheme::Http | policy::Scheme::Https)
                    );
                let safe = crate::store::config_stack::safe_directories(stack)?;
                let mut trust = None;
                for setting in stack {
                    let entry = &setting.entry;
                    let Some(reason) = config_refusal(entry) else {
                        continue;
                    };
                    match reason {
                        // Pack service settings are consumed only by the selected
                        // named SSH remote above. Other helpers remain forbidden.
                        Refusal::RemoteHelper if pack_setting(entry) => {}
                        Refusal::ConfigInclude => {}
                        Refusal::Hooks => {}
                        // LFS metadata has no transport action. Only the destination's
                        // conversion layer can select and authorize a driver.
                        Refusal::Filter
                            if entry.section.as_ref() == b"lfs" || setting.protected() => {}
                        // The Smart HTTP client checks the effective URL,
                        // TLS, header syntax and framing before any request.
                        Refusal::NetworkOverride if client::is_extra_header(entry) => {}
                        Refusal::CredentialHelper if credential => {
                            if !setting.protected()
                                && let Some(repo) = repo
                            {
                                let trusted = if let Some(trusted) = trust {
                                    trusted
                                } else {
                                    let trusted = repo.execution_trusted(&safe)?;
                                    trust = Some(trusted);
                                    trusted
                                };
                                if !trusted {
                                    return Err(Refusal::UntrustedRepository.into());
                                }
                            }
                        }
                        Refusal::CredentialHelper => {}
                        // Protected protocol allow rules feed the submodule policy.
                        Refusal::NetworkOverride
                            if entry.section.as_ref() == b"protocol" && setting.protected() => {}
                        Refusal::ExternalSsh if entry.subsection.is_none() => {}
                        Refusal::RemoteHelper
                        | Refusal::Filter
                        | Refusal::NetworkOverride
                        | Refusal::ExternalSsh
                        | Refusal::AskPass
                        | Refusal::FsMonitor
                        | Refusal::Signing => {
                            use crate::store::config_stack::Scope;
                            let allowed = match setting.scope {
                                Scope::System | Scope::Global => setting.protected(),
                                Scope::Local | Scope::Worktree | Scope::Command => false,
                            };
                            if !allowed {
                                return Err(reason.into());
                            }
                        }
                        Refusal::InvalidUrl
                        | Refusal::UnsupportedScheme
                        | Refusal::ProtocolPolicy
                        | Refusal::Allocation
                        | Refusal::UntrustedRepository => return Err(reason.into()),
                    }
                }
            } else if let Some(repo) = repo {
                check_repository_config(repo, external_ssh, false)?;
            }
            Ok(Approved {
                url: endpoint.to_vec(),
                named,
                executable,
            })
        })
        .collect()
}

/// Local paths use the file policy. SCP spellings and SSH aliases use SSH.
fn protocol_class(endpoint: &[u8]) -> Result<Option<policy::Scheme>, Error> {
    if local::path(endpoint)?.is_some() {
        Ok(None)
    } else if ssh::is_ssh(endpoint) {
        Ok(Some(policy::Scheme::Ssh))
    } else {
        Ok(Some(policy::scheme(endpoint)?))
    }
}

/// Apply Git's protocol allow policy to a transport that a submodule
/// operation starts for a URL the user did not name directly
/// (`GIT_PROTOCOL_FROM_USER=0`). `GIT_ALLOW_PROTOCOL` is an exact list.
/// Otherwise the last protected `protocol.<name>.allow`, then
/// `protocol.allow`, decides; repository-local values are ignored here.
/// Unset, `file` defaults to `user`, which this context denies.
pub(crate) fn submodule_protocol(
    repo: &Repository,
    endpoint: &[u8],
    options: &Options,
) -> Result<(), Error> {
    let class = protocol_class(endpoint)?;
    let name = policy::protocol_name(class);
    let denied = || {
        Error::Protocol(match class {
            None => "transport 'file' not allowed for a submodule",
            Some(policy::Scheme::Http) => "transport 'http' not allowed for a submodule",
            Some(policy::Scheme::Https) => "transport 'https' not allowed for a submodule",
            Some(policy::Scheme::Git) => "transport 'git' not allowed for a submodule",
            Some(policy::Scheme::Ssh) => "transport 'ssh' not allowed for a submodule",
        })
    };
    if let Some(list) = crate::environment::var_os("GIT_ALLOW_PROTOCOL") {
        let allowed = list
            .as_encoded_bytes()
            .split(|&byte| byte == b':')
            .any(|entry| entry == name);
        return if allowed { Ok(()) } else { Err(denied()) };
    }
    let mut specific = None;
    let mut general = None;
    if let Some(stack) = config_stack(Some(repo), options)? {
        for setting in stack.iter().filter(|setting| setting.protected()) {
            let entry = &setting.entry;
            if entry.section.as_ref() != b"protocol" || entry.name != b"allow" {
                continue;
            }
            match entry.subsection.as_deref() {
                Some(scheme) if scheme == name => specific = Some(entry.value.clone()),
                None => general = Some(entry.value.clone()),
                Some(_) => {}
            }
        }
    }
    match specific.or(general) {
        None if class.is_none() => Err(denied()),
        None => Ok(()),
        Some(Some(value)) if value == b"always" => Ok(()),
        Some(Some(value)) if value == b"never" || value == b"user" => Err(denied()),
        Some(_) => Err(Error::Protocol("unknown protocol allow policy")),
    }
}

/// Apply `GIT_ALLOW_PROTOCOL`, `protocol.<name>.allow` and `protocol.allow`
/// to the approved endpoint class before any connection is opened, and keep
/// the unauthenticated daemon transport read-only.
fn check_protocol(
    entries: &[&crate::store::config::Entry],
    endpoint: &[u8],
    class: Option<policy::Scheme>,
    push: bool,
) -> Result<(), Error> {
    if push && class.is_some_and(|scheme| !policy::may_push(scheme)) {
        return Err(Error::Protocol("the git:// transport is read-only"));
    }
    // Validate the whole push list before opening even the first peer.
    // local::path has already parsed local and SSH endpoints.
    match class {
        Some(policy::Scheme::Http | policy::Scheme::Https) => {
            client::http_uri(endpoint)?;
        }
        Some(policy::Scheme::Git) => {
            daemon::Target::parse(endpoint)?;
        }
        Some(policy::Scheme::Ssh) | None => {}
    }
    let name = policy::protocol_name(class);
    if let Some(list) = crate::environment::var_os("GIT_ALLOW_PROTOCOL") {
        let allowed = list
            .as_encoded_bytes()
            .split(|&byte| byte == b':')
            .any(|item| item == name);
        return if allowed {
            Ok(())
        } else {
            Err(Refusal::ProtocolPolicy.into())
        };
    }
    let mut specific = None;
    let mut general = None;
    for entry in entries {
        if entry.section.as_ref() != b"protocol" || entry.name != b"allow" {
            continue;
        }
        let value = entry.value.as_deref().unwrap_or_default();
        let parsed = policy::protocol_policy(value)
            .ok_or(Error::Protocol("invalid protocol.allow policy"))?;
        match entry.subsection.as_deref() {
            Some(subsection) if subsection == name => specific = Some(parsed),
            Some(_) => {}
            None => general = Some(parsed),
        }
    }
    let selected = specific
        .or(general)
        .unwrap_or_else(|| policy::default_protocol_policy(class));
    let from_user = crate::environment::var_os("GIT_PROTOCOL_FROM_USER").is_none_or(|value| {
        let value = value.as_encoded_bytes();
        ![b"0".as_slice(), b"false", b"no", b"off"]
            .iter()
            .any(|off| value.eq_ignore_ascii_case(off))
    });
    if policy::protocol_permits(selected, from_user) {
        Ok(())
    } else {
        Err(Refusal::ProtocolPolicy.into())
    }
}

fn check_environment(class: Option<policy::Scheme>, options: &Options) -> Result<bool, Error> {
    let external_ssh = class == Some(policy::Scheme::Ssh) && options.ssh_runner.is_some();
    if crate::environment::var_os("GIT_PROXY_COMMAND").is_some()
        || (!external_ssh
            && ["GIT_SSH", "GIT_SSH_COMMAND", "GIT_SSH_VARIANT"]
                .iter()
                .any(|key| crate::environment::var_os(key).is_some()))
    {
        return Err(Refusal::ExternalSsh.into());
    }
    if crate::environment::var_os("GIT_SSL_NO_VERIFY").is_some()
        || (options.config_overrides.is_none()
            && (crate::environment::var_os("GIT_CONFIG_PARAMETERS").is_some()
                || (!external_ssh && crate::environment::var_os("GIT_CONFIG_COUNT").is_some())))
    {
        return Err(Refusal::NetworkOverride.into());
    }
    Ok(external_ssh)
}

fn configuration(repo: &Repository) -> impl Iterator<Item = &crate::store::config::Entry> {
    std::iter::once(repo.inner.config())
        .chain(repo.inner.worktree_config())
        .flat_map(crate::store::config::Config::entries)
}

fn check_configuration(repo: &Repository, external_ssh: bool) -> Result<(), Error> {
    // A local peer serves objects. Its filters are neither inherited by
    // the destination nor run when reading blobs.
    check_repository_config(repo, external_ssh, true)
}

fn check_repository_config(repo: &Repository, external_ssh: bool, peer: bool) -> Result<(), Error> {
    for entry in configuration(repo) {
        if let Some(reason) = config_refusal(entry)
            && (peer || !pack_setting(entry))
            && !(reason == Refusal::Filter && (peer || entry.section.as_ref() == b"lfs"))
            && !(reason == Refusal::ExternalSsh && external_ssh && entry.subsection.is_none())
        {
            return Err(reason.into());
        }
    }
    Ok(())
}

fn config_refusal(entry: &crate::store::config::Entry) -> Option<Refusal> {
    let disabled = entry.value.as_deref().is_some_and(|value| {
        value.is_empty()
            || [b"no".as_slice(), b"off", b"false", b"0"]
                .iter()
                .any(|v| value.eq_ignore_ascii_case(v))
    });
    if entry.section.as_ref() == b"core" && entry.name == b"gitproxy" && !disabled {
        return Some(Refusal::NetworkOverride);
    }
    // Only protected configuration may grant unconditional transport access.
    // Keep local restrictions (never/user) in check_protocol.
    if entry.section.as_ref() == b"protocol"
        && entry.name == b"allow"
        && entry.value.as_deref() == Some(b"always")
    {
        return Some(Refusal::NetworkOverride);
    }
    policy::config_refusal(&entry.section, &entry.name, disabled)
}

fn check_hooks(repo: &Repository, hooks: &[&[u8]]) -> Result<(), Error> {
    let common = repo.inner.shared();
    if let Some(meta) = common.lstat(b"hooks")? {
        if meta.kind != Kind::Dir {
            return Err(Refusal::Hooks.into());
        }
        for (name, kind) in common.read_dir(b"hooks")? {
            if hooks.contains(&name.as_slice()) && kind != Kind::Dir {
                return Err(Refusal::Hooks.into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod dst_quarantine;
