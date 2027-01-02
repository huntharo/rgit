//! Validated bundle plans and bounded, representation-consistent downloads.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError},
    thread,
};

use rgit_kernel::{
    oid::{ObjectKind, Oid},
    transport::Scheme,
};
use ureq::http::{
    Uri,
    header::{self, HeaderMap, HeaderValue},
};

use crate::{Repository, bundle::BundleHeader, fsx::Anchor, write::failpoint};

use super::{
    Cancellation, Error, Options,
    client::{HttpAgent, resolve_http_version},
    h2::HttpVersion,
    local::Peer,
    promisor::Filter,
    quarantine::PrivateDir,
};

#[cfg(test)]
mod dst;
mod fanout;
use fanout::{Fanout, Outcome, Span, Step, Task, Work};

const MAX_DOWNLOAD: u64 = 520 * 1024 * 1024;
const RANGE_MIN: u64 = 4 * 1024 * 1024;
/// Concurrent requests across every bundle in one list.
pub(super) const MAX_CONNECTIONS: usize = 4;
/// Each connection holds one buffer of this size.
const CHUNK: usize = 256 * 1024;
/// A bundle header usually fits here. Inspect it before the pack arrives.
const FIRST_CHUNK: usize = 16 * 1024;
const MAX_BUNDLES: usize = 16;

fn safe_segment_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~".contains(&byte)
}

pub(super) fn validate(text: &str) -> Result<Uri, Error> {
    parse_url(text, false)
}

fn parse_url(text: &str, allow_test_http: bool) -> Result<Uri, Error> {
    if text.len() > 8192
        || !text.is_ascii()
        || text.bytes().any(|byte| byte <= b' ' || byte == 127)
        || text.contains(['\\', '#', '?', '@'])
    {
        return Err(Error::InvalidBundleUri);
    }
    let uri: Uri = text.parse().map_err(|_| Error::InvalidBundleUri)?;
    let authority = uri.authority().ok_or(Error::InvalidBundleUri)?;
    let host = authority.host();
    let https = text.starts_with("https://") && uri.scheme_str() == Some("https");
    let test_http = cfg!(test)
        && allow_test_http
        && text.starts_with("http://")
        && matches!(host, "127.0.0.1" | "[::1]");
    if !(https || test_http)
        || host.is_empty()
        || !host
            .bytes()
            .all(|byte| safe_segment_byte(byte) || b"[]:".contains(&byte))
        || host.starts_with('-')
        || authority.port().is_some_and(|port| port.as_u16() == 0)
        || (authority.as_str() != host && authority.port().is_none())
        || !uri.path().starts_with('/')
        || uri.path().len() < 2
    {
        return Err(Error::InvalidBundleUri);
    }
    // Decode only unreserved bytes for validation, so path normalization
    // cannot introduce separators, transport parameters or dot segments.
    for segment in uri.path()[1..].split('/') {
        let mut decoded = Vec::with_capacity(segment.len());
        let mut bytes = segment.as_bytes();
        while let Some((&first, tail)) = bytes.split_first() {
            let (byte, rest) = if first == b'%' {
                let [a, b, rest @ ..] = tail else {
                    return Err(Error::InvalidBundleUri);
                };
                let nibble = |byte: u8| char::from(byte).to_digit(16).map(|n| n as u8);
                (
                    (nibble(*a).ok_or(Error::InvalidBundleUri)? << 4)
                        | nibble(*b).ok_or(Error::InvalidBundleUri)?,
                    rest,
                )
            } else {
                (first, tail)
            };
            if !safe_segment_byte(byte) {
                return Err(Error::InvalidBundleUri);
            }
            decoded.push(byte);
            bytes = rest;
        }
        if matches!(decoded.as_slice(), b"" | b"." | b"..") {
            return Err(Error::InvalidBundleUri);
        }
    }
    Ok(uri)
}

struct Entry {
    uri: Uri,
    filter: Option<Filter>,
    token: Option<u64>,
}

/// Selected bundles in download order.
#[derive(Default)]
pub(super) struct Plan {
    entries: Vec<Entry>,
    /// Newest first by creation token. Stop at the first bundle whose
    /// prerequisites are already present, as Git does.
    walk: bool,
}

impl Plan {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Default)]
struct Attributes {
    uri: Option<Uri>,
    filter: Option<Filter>,
    token: Option<u64>,
}

/// The local reader and wire server expose the same configured records.
/// The client validates URLs independently before opening any connection.
pub(super) fn advertised(repo: &Repository) -> Result<Option<Vec<Vec<u8>>>, Error> {
    if !repo
        .config_bool("uploadpack.advertisebundleuris")?
        .unwrap_or(false)
    {
        return Ok(None);
    }
    let mut records = Vec::new();
    for entry in super::configuration(repo).filter(|e| e.section.as_ref() == b"bundle") {
        let mut record = b"bundle.".to_vec();
        if let Some(id) = &entry.subsection {
            if id.is_empty() || !id.iter().copied().all(safe_segment_byte) {
                return Err(Error::Protocol("invalid bundle identifier"));
            }
            record.extend_from_slice(id);
            record.push(b'.');
        }
        record.extend_from_slice(&entry.name);
        record.push(b'=');
        record.extend_from_slice(entry.value.as_deref().unwrap_or_default());
        if record.iter().any(u8::is_ascii_control)
            || record.len() > rgit_kernel::pktline::MAX_PACKET - 4
        {
            return Err(Error::Protocol("invalid bundle advertisement"));
        }
        records.push(record);
    }
    Ok(Some(records))
}

pub(super) fn plan(
    peer: &mut Peer<'_>,
    explicit: Option<Uri>,
    enabled: bool,
    filter: Option<&Filter>,
) -> Result<Plan, Error> {
    let plan = if let Some(uri) = explicit {
        Plan {
            entries: vec![Entry {
                uri,
                filter: filter.cloned(),
                token: None,
            }],
            walk: false,
        }
    } else if enabled {
        parse_list(&peer.bundle_uris()?, filter)?
    } else {
        Plan::default()
    };
    if !plan.is_empty() {
        // Seeding installs objects and can take minutes. Check the discovery
        // session's status first, and do not leave it idle meanwhile.
        peer.close()?;
    }
    Ok(plan)
}

fn parse_list(lines: &[Vec<u8>], filter: Option<&Filter>) -> Result<Plan, Error> {
    if lines.is_empty() {
        return Ok(Plan::default());
    }
    let invalid = Error::Protocol("malformed or unsupported bundle URI list");
    let mut keys = BTreeSet::new();
    let mut entries = BTreeMap::<&[u8], Attributes>::new();
    let mut version = false;
    let mut any = false;
    let mut tokens = false;
    for line in lines {
        let Some(equal) = line.iter().position(|&byte| byte == b'=') else {
            return Err(invalid);
        };
        let (key, value) = (&line[..equal], &line[equal + 1..]);
        if value.iter().any(u8::is_ascii_control) || !keys.insert(key.to_ascii_lowercase()) {
            return Err(invalid);
        }
        let key = key
            .strip_prefix(b"bundle.")
            .ok_or(Error::Protocol("invalid bundle URI key"))?;
        if key.eq_ignore_ascii_case(b"version") && value == b"1" {
            version = true;
        } else if key.eq_ignore_ascii_case(b"mode") && matches!(value, b"all" | b"any") {
            any = value == b"any";
        } else if key.eq_ignore_ascii_case(b"heuristic")
            && value.eq_ignore_ascii_case(b"creationToken")
        {
            tokens = true;
        } else if let Some(dot) = key.iter().rposition(|&byte| byte == b'.') {
            let (id, attribute) = (&key[..dot], &key[dot + 1..]);
            if id.is_empty() || !id.iter().copied().all(safe_segment_byte) {
                return Err(invalid);
            }
            let entry = entries.entry(id).or_default();
            if attribute.eq_ignore_ascii_case(b"uri") {
                entry.uri = Some(validate(
                    std::str::from_utf8(value).map_err(|_| Error::InvalidBundleUri)?,
                )?);
            } else if attribute.eq_ignore_ascii_case(b"filter") {
                entry.filter = Some(Filter::parse_simple(value)?);
            } else if attribute.eq_ignore_ascii_case(b"creationToken") {
                if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
                    return Err(invalid);
                }
                entry.token = std::str::from_utf8(value)
                    .ok()
                    .and_then(|value| value.parse().ok());
                if entry.token.is_none() {
                    return Err(invalid);
                }
            } else if !attribute.eq_ignore_ascii_case(b"location") {
                return Err(invalid);
            }
        } else {
            return Err(invalid);
        }
    }
    // The v2 dialog defaults to version 1 and mode all when omitted.
    if (!version && keys.contains(b"bundle.version".as_slice())) || entries.len() > MAX_BUNDLES {
        return Err(invalid);
    }
    let mut selected = Vec::new();
    for entry in entries.into_values() {
        let Some(uri) = entry.uri else {
            return Err(invalid);
        };
        if tokens && entry.token.is_none() {
            return Err(invalid);
        }
        if entry.filter.as_ref() == filter {
            selected.push(Entry {
                uri,
                filter: entry.filter,
                token: entry.token,
            });
        }
    }
    if tokens {
        // Git walks the tokens whatever the mode says. Equal tokens keep the
        // order of their identifiers.
        selected.sort_by_key(|entry| std::cmp::Reverse(entry.token));
    } else if any {
        selected.sort_by_key(|entry| std::cmp::Reverse(entry.token));
        selected.truncate(1);
    } else {
        selected.sort_by_key(|entry| entry.token);
    }
    Ok(Plan {
        entries: selected,
        walk: tokens,
    })
}

/// Whether every prerequisite is a commit in the local object database.
fn prerequisites_present(
    header: &BundleHeader,
    db: &crate::store::odb::ObjectDatabase,
) -> Result<bool, Error> {
    let mut reader = crate::store::odb::ReadSession::new(db);
    for prerequisite in &header.prerequisites {
        match reader.read(prerequisite.oid()) {
            Ok(object) if object.kind == ObjectKind::Commit => {}
            Ok(_) => return Err(Error::Protocol("bundle prerequisite is not a commit")),
            Err(crate::store::Error::MissingObject(_)) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}

pub(super) fn seed(
    repo: &Repository,
    root: &Anchor,
    plan: Plan,
    options: &Options,
    promisor_remote: Option<&[u8]>,
    congestion_override: Option<&super::HttpCongestionControl>,
) -> Result<BTreeSet<Oid>, Error> {
    if plan.is_empty() {
        return Ok(BTreeSet::new());
    }
    let directory = PrivateDir::new(root, ".rgit-bundle-download-")?;
    let scratch = directory.anchor()?;
    let budget = options
        .bundle_max_bytes
        .map_or(MAX_DOWNLOAD, |limit| limit.get().min(MAX_DOWNLOAD));
    let config = super::config_stack(Some(repo), options)?;
    let congestion = match congestion_override {
        Some(policy) => policy.clone(),
        None => super::http_congestion_control(Some(repo), options, config.as_deref())?,
    };
    let version_entries: Vec<crate::store::config::Entry> = match &config {
        Some(stack) => stack
            .iter()
            .filter(|s| super::client::is_http_version(&s.entry))
            .map(|s| s.entry.clone())
            .collect(),
        None => super::configuration(repo)
            .filter(|e| super::client::is_http_version(e))
            .cloned()
            .collect(),
    };
    let http = HttpAgent::new(options, Scheme::Https, congestion);
    let db = repo.inner.local_object_database()?;
    let ready = |file: &mut File| prerequisites_present(&BundleHeader::read(file)?, &db);
    let count = Downloads {
        agent: &http,
        version_entries: &version_entries,
        scratch: &scratch,
        cancel: &options.cancellation,
        threshold: RANGE_MIN,
        ready: plan
            .walk
            .then_some(&ready as &(dyn Fn(&mut File) -> Result<bool, Error> + Sync)),
    }
    .run(plan.entries.iter().map(|entry| &entry.uri), budget)?;
    options.cancellation.check()?;
    let mut pending = Vec::new();
    for (index, entry) in plan.entries.into_iter().enumerate().take(count) {
        let name = scratch_name(index);
        let header = BundleHeader::read(&mut scratch.open_read(&name)?.0)?;
        pending.push((name, header, entry.filter));
    }
    if plan.walk {
        // The walk ends at the bundle that can be installed first.
        pending.reverse();
    }
    let mut haves = BTreeSet::new();
    while !pending.is_empty() {
        let mut ready = None;
        for (index, (_, header, _)) in pending.iter().enumerate() {
            if prerequisites_present(header, &db)? {
                ready = Some(index);
                break;
            }
        }
        let (name, _, filter) =
            pending.remove(ready.ok_or(Error::Protocol("bundle prerequisites are unavailable"))?);
        options.cancellation.check()?;
        failpoint("bundle-uri.before-quarantine")?;
        let header = options.cancellation.finish(
            repo.unbundle_transport(
                scratch.open_read(&name)?.0,
                filter.clone(),
                Some(&options.cancellation),
                || {
                    let remote = promisor_remote.ok_or(crate::Error::UnsupportedCapability(
                        "filtered bundle requires a named promisor remote",
                    ))?;
                    let filter = filter.as_ref().ok_or(crate::Error::UnsupportedCapability(
                        "filtered bundle requires a filter",
                    ))?;
                    super::promisor::install_config(repo, remote, filter)
                        .map_err(|error| crate::Error::Other(Box::new(error)))
                },
            )
            .map_err(Error::from),
        )?;
        let mut reader = crate::store::odb::ReadSession::new(&db);
        for head in header.heads {
            if reader.read(head.id.oid())?.kind == ObjectKind::Commit {
                haves.insert(head.id.oid());
                if haves.len() > super::wire::MAX_REFS {
                    return Err(Error::Protocol("bundle seed exceeds negotiation limit"));
                }
            }
        }
    }
    Ok(haves)
}

fn unique(headers: &HeaderMap, name: header::HeaderName) -> Option<&HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn length(headers: &HeaderMap) -> Option<u64> {
    let raw = unique(headers, header::CONTENT_LENGTH)?.to_str().ok()?;
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn strong_etag(headers: &HeaderMap) -> Option<&HeaderValue> {
    let value = unique(headers, header::ETAG)?;
    let bytes = value.as_bytes();
    match bytes {
        [b'"', body @ .., b'"']
            if body
                .iter()
                .all(|byte| *byte == 0x21 || (0x23..=0x7e).contains(byte)) =>
        {
            Some(value)
        }
        _ => None,
    }
}

#[derive(Debug)]
struct Validator {
    name: header::HeaderName,
    value: HeaderValue,
}

fn validator(headers: &HeaderMap) -> Option<Validator> {
    if headers.contains_key(header::ETAG) {
        return Some(Validator {
            name: header::ETAG,
            value: strong_etag(headers)?.clone(),
        });
    }
    let modified = unique(headers, header::LAST_MODIFIED)?;
    let date = unique(headers, header::DATE)?;
    // A dated validator without a strong ETag requires evidence of age.
    // Use a conservative margin for Date and Last-Modified clock skew.
    if http_seconds(date)? - http_seconds(modified)? < 60 {
        return None;
    }
    Some(Validator {
        name: header::LAST_MODIFIED,
        value: modified.clone(),
    })
}

fn http_seconds(header: &HeaderValue) -> Option<i64> {
    let bytes = header.as_bytes();
    let [
        _,
        _,
        _,
        b',',
        b' ',
        d1,
        d2,
        b' ',
        m1,
        m2,
        m3,
        b' ',
        y1,
        y2,
        y3,
        y4,
        b' ',
        h1,
        h2,
        b':',
        n1,
        n2,
        b':',
        s1,
        s2,
        b' ',
        b'G',
        b'M',
        b'T',
    ] = *bytes
    else {
        return None;
    };
    let num = |bytes: &[u8]| -> Option<i64> {
        bytes.iter().try_fold(0i64, |n, byte| {
            Some(n * 10 + i64::from(char::from(*byte).to_digit(10)?))
        })
    };
    let day = num(&[d1, d2])?;
    let months = [
        b"Jan", b"Feb", b"Mar", b"Apr", b"May", b"Jun", b"Jul", b"Aug", b"Sep", b"Oct", b"Nov",
        b"Dec",
    ];
    let month = months.iter().position(|name| **name == [m1, m2, m3])?;
    let year = num(&[y1, y2, y3, y4])?;
    let (hour, minute, second) = (num(&[h1, h2])?, num(&[n1, n2])?, num(&[s1, s2])?);
    let leap = i64::from(year % 4 == 0 && (year % 100 != 0 || year % 400 == 0));
    let days = [31, 28 + leap, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if year == 0 || !(1..=days[month]).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let prior = year - 1;
    let elapsed = prior * 365 + prior / 4 - prior / 100
        + prior / 400
        + days[..month].iter().sum::<i64>()
        + day
        - 1;
    Some(elapsed * 86_400 + hour * 3600 + minute * 60 + second)
}

fn identity(headers: &HeaderMap) -> bool {
    !headers.contains_key(header::CONTENT_ENCODING)
        || unique(headers, header::CONTENT_ENCODING)
            .is_some_and(|value| value.as_bytes() == b"identity")
}

fn scratch_name(index: usize) -> Vec<u8> {
    format!("bundle-{index}").into_bytes()
}

type Ready<'a> = &'a (dyn Fn(&mut File) -> Result<bool, Error> + Sync);

/// One private scratch file and the identity its range requests must match.
struct Target {
    url: String,
    version: HttpVersion,
    file: Mutex<File>,
    validator: OnceLock<Validator>,
}

/// Fetch a bundle list over a fixed number of connections. Scratch files are
/// private to this operation, so they need no durability barrier. Quarantine
/// verifies and syncs the pack before it becomes visible.
struct Downloads<'a> {
    agent: &'a HttpAgent,
    version_entries: &'a [crate::store::config::Entry],
    scratch: &'a Anchor,
    cancel: &'a Cancellation,
    threshold: u64,
    /// Reports whether a header's prerequisites exist. Set for ordered walks.
    ready: Option<Ready<'a>>,
}

struct Shared {
    plan: Fanout,
    errors: BTreeMap<usize, Error>,
}

struct Workers<'a> {
    downloads: &'a Downloads<'a>,
    targets: Vec<Target>,
    shared: Mutex<Shared>,
    wake: Condvar,
}

impl Downloads<'_> {
    /// Return how many leading bundles were needed and completed.
    fn run<'u>(
        &self,
        uris: impl ExactSizeIterator<Item = &'u Uri>,
        budget: u64,
    ) -> Result<usize, Error> {
        self.cancel.check()?;
        let plan = Fanout::new(
            uris.len(),
            budget,
            self.threshold,
            MAX_CONNECTIONS as u64,
            self.ready.is_some(),
        );
        let targets = uris
            .enumerate()
            .map(|(index, uri)| {
                Ok(Target {
                    url: uri.to_string(),
                    version: resolve_http_version(uri, self.version_entries.iter()),
                    file: Mutex::new(self.scratch.create_new(&scratch_name(index), 0o600)?),
                    validator: OnceLock::new(),
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let workers = Workers {
            downloads: self,
            targets,
            shared: Mutex::new(Shared {
                plan,
                errors: BTreeMap::new(),
            }),
            wake: Condvar::new(),
        };
        thread::scope(|scope| {
            for _ in 1..MAX_CONNECTIONS {
                scope.spawn(|| workers.work());
            }
            workers.work();
        });
        let mut shared = workers
            .shared
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        self.cancel.check()?;
        shared.plan.result().map_err(|failed| {
            shared
                .errors
                .remove(&failed)
                .unwrap_or(Error::Protocol("bundle download failed"))
        })
    }
}

/// Report a panic as an error. A worker that vanished without recording its
/// task would leave the others waiting forever.
fn contain<T>(work: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    catch_unwind(AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err(io::Error::other("bundle worker panicked").into()))
}

impl Workers<'_> {
    fn shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn work(&self) {
        let mut shared = self.shared();
        loop {
            let task = match shared.plan.next() {
                Step::Run(task) => task,
                Step::Wait => {
                    shared = self
                        .wake
                        .wait(shared)
                        .unwrap_or_else(PoisonError::into_inner);
                    continue;
                }
                Step::Done => return,
            };
            drop(shared);
            let result = contain(|| self.execute(&task));
            shared = self.shared();
            let complete = self.record(&mut shared, &task, result);
            if complete && self.downloads.ready.is_some() {
                drop(shared);
                let ready = contain(|| self.ready(task.job));
                shared = self.shared();
                match ready {
                    Ok(true) => shared.plan.satisfied(task.job),
                    Ok(false) => {}
                    Err(error) => {
                        shared.plan.fail(task.job);
                        shared.errors.entry(task.job).or_insert(error);
                    }
                }
            }
            self.wake.notify_all();
        }
    }

    fn record(&self, shared: &mut Shared, task: &Task, result: Result<Outcome, Error>) -> bool {
        let outcome = result.unwrap_or_else(|error| {
            shared.errors.entry(task.job).or_insert(error);
            Outcome::Failed
        });
        shared.plan.finish(task, outcome)
    }

    fn active(&self, task: &Task) -> bool {
        self.shared().plan.active(task)
    }

    fn file(&self, job: usize) -> Result<MutexGuard<'_, File>, Error> {
        Ok(self.targets[job]
            .file
            .lock()
            .map_err(|_| io::Error::other("bundle file lock poisoned"))?)
    }

    fn ready(&self, job: usize) -> Result<bool, Error> {
        let Some(ready) = self.downloads.ready else {
            return Ok(false);
        };
        ready(&mut self.downloads.scratch.open_read(&scratch_name(job))?.0)
    }

    fn execute(&self, task: &Task) -> Result<Outcome, Error> {
        self.downloads.cancel.check()?;
        match task.work {
            Work::Probe => self.probe(task.job),
            Work::Span(span) => self.span(task, span),
            Work::Stream(limit) => self.stream(task, limit),
            Work::OverBudget => Err(Error::Protocol("bundle exceeds download budget")),
        }
    }

    fn probe(&self, job: usize) -> Result<Outcome, Error> {
        let target = &self.targets[job];
        let mut req_headers = HeaderMap::new();
        req_headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        let probe = self.downloads.agent.send(
            "HEAD",
            &target.url,
            &req_headers,
            None,
            true,
            target.version,
            self.downloads.cancel,
        )?;
        if (300..400).contains(&probe.status) {
            return Err(Error::InvalidBundleUri);
        }
        let headers = &probe.headers;
        // An empty bundle is invalid. Some servers report zero for a body
        // they did not measure, so ask again with GET.
        let len = length(headers).filter(|&len| probe.status == 200 && len != 0);
        let ranges = identity(headers)
            && unique(headers, header::ACCEPT_RANGES)
                .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"bytes"))
            && validator(headers).is_some_and(|value| target.validator.set(value).is_ok());
        Ok(Outcome::Probed { len, ranges })
    }

    fn stream(&self, task: &Task, limit: u64) -> Result<Outcome, Error> {
        {
            let mut file = self.file(task.job)?;
            file.set_len(0)?;
            file.rewind()?;
        }
        let target = &self.targets[task.job];
        let mut req_headers = HeaderMap::new();
        req_headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        let response = self.downloads.agent.send(
            "GET",
            &target.url,
            &req_headers,
            None,
            true,
            target.version,
            self.downloads.cancel,
        )?;
        if (300..400).contains(&response.status) {
            return Err(Error::InvalidBundleUri);
        }
        if response.status != 200 {
            return Err(Error::HttpStatus(response.status));
        }
        let exact = length(&response.headers);
        if !identity(&response.headers)
            || exact.is_some_and(|len| !self.shared().plan.resize(task.job, len))
        {
            return Err(Error::Protocol("unsupported bundle encoding or size"));
        }
        if exact.is_some() {
            // Later bundles can start once this length is admitted.
            self.wake.notify_all();
        }
        let Some(len) = self.copy(task, response.body, 0, exact.unwrap_or(limit))? else {
            return Ok(Outcome::Abandoned);
        };
        if exact.is_some_and(|expected| expected != len) {
            return Err(Error::Protocol(
                "bundle body length differs from Content-Length",
            ));
        }
        Ok(Outcome::Whole(len))
    }

    fn span(&self, task: &Task, span: Span) -> Result<Outcome, Error> {
        let Span { start, end, total } = span;
        let target = &self.targets[task.job];
        let validator = target.validator.get().ok_or(Error::BundleChanged)?;
        let mut req_headers = HeaderMap::new();
        req_headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        req_headers.insert(
            header::RANGE,
            HeaderValue::from_str(&format!("bytes={start}-{end}"))
                .map_err(|_| Error::Protocol("invalid Range header"))?,
        );
        req_headers.insert(header::IF_RANGE, validator.value.clone());
        let response = self.downloads.agent.send(
            "GET",
            &target.url,
            &req_headers,
            None,
            true,
            target.version,
            self.downloads.cancel,
        )?;
        if (300..400).contains(&response.status) {
            return Err(Error::InvalidBundleUri);
        }
        if response.status != 206 {
            return Ok(Outcome::Refused);
        }
        let headers = &response.headers;
        let expected = format!("bytes {start}-{end}/{total}");
        let size = end + 1 - start;
        if !identity(headers)
            || unique(headers, validator.name.clone()) != Some(&validator.value)
            || unique(headers, header::CONTENT_RANGE)
                .is_none_or(|value| value.as_bytes() != expected.as_bytes())
            || headers.contains_key(header::CONTENT_LENGTH) && length(headers) != Some(size)
        {
            return Err(Error::BundleChanged);
        }
        match self.copy(task, response.body, start, size)? {
            None => Ok(Outcome::Abandoned),
            Some(len) if len == size => Ok(Outcome::Part),
            Some(_) => Err(Error::BundleChanged),
        }
    }

    /// Write a response at its offset. Return `None` if the scheduler no
    /// longer needs it. Only one worker writes any given interval.
    fn copy(
        &self,
        task: &Task,
        mut reader: impl Read,
        start: u64,
        limit: u64,
    ) -> Result<Option<u64>, Error> {
        let mut buffer = vec![0; CHUNK];
        let mut received = 0u64;
        // The header is a prefix of the bundle. Retry only after doubling the
        // prefix, so a long header is parsed in linear total work.
        let mut inspect = (start == 0 && self.downloads.ready.is_some()).then_some(0);
        loop {
            let size = if received == 0 { FIRST_CHUNK } else { CHUNK };
            let mut filled = 0;
            while filled < size {
                self.downloads.cancel.check()?;
                if !self.active(task) {
                    return Ok(None);
                }
                match reader.read(&mut buffer[filled..size]) {
                    Ok(0) => break,
                    Ok(read) => filled += read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error.into()),
                }
            }
            if filled == 0 {
                return Ok(Some(received));
            }
            if received + filled as u64 > limit {
                return Err(Error::Protocol("bundle exceeds response byte budget"));
            }
            {
                let mut file = self.file(task.job)?;
                file.seek(SeekFrom::Start(start + received))?;
                file.write_all(&buffer[..filled])?;
            }
            received += filled as u64;
            if inspect.is_some_and(|next| received >= next) {
                // A partial header does not parse. The completed file decides.
                if self.ready(task.job).unwrap_or(false) {
                    self.shared().plan.satisfied(task.job);
                    self.wake.notify_all();
                    inspect = None;
                } else {
                    inspect = Some(received * 2);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_urls_fail_closed_across_scheme_and_parameter_classes() {
        // GHSA-m98c-vgpc-9655 and CVE-2026-62960 classes. Exercise the
        // allowlist offline and independently of I/O or subprocess behavior.
        let suffixes = [
            "seed.bundle",
            "nested/seed.bundle",
            "../seed.bundle",
            "%2e%2E/seed.bundle",
            "nested%2fseed.bundle",
            "nested%5cseed.bundle",
            "nested\\seed.bundle",
            "seed.bundle?param=value",
            "seed.bundle#fragment",
            "seed;param=value",
            "seed%3bparam",
            "seed%3fparam",
            "seed%252fparam",
            "seed%00.bundle",
            "seed%0a.bundle",
            "seed%0D.bundle",
            "seed\r.bundle",
            "seed\n.bundle",
            "seed\0.bundle",
            "seed\t.bundle",
            "seed .bundle",
            "seed%.bundle",
            "nested//seed.bundle",
        ];
        for prefix in [
            "https://host.test/",
            "http://host.test/",
            "http://127.0.0.1/",
            "http://[::1]/",
            "file://host.test/",
            "ssh://host.test/",
            "git://host.test/",
            "ext::",
            "fd::",
            "\\\\host\\share\\",
            "/rooted/",
            "../",
            "",
        ] {
            for (index, suffix) in suffixes.iter().enumerate() {
                let text = format!("{prefix}{suffix}");
                assert_eq!(
                    validate(&text).is_ok(),
                    prefix == "https://host.test/" && index < 2,
                    "{text:?}"
                );
            }
        }
        for authority in [
            "host.test:0",
            "host.test:",
            "host.test:65536",
            "user@host.test",
            "host%2eexample.test",
            "host.test:service",
            "-host.test",
        ] {
            assert!(
                validate(&format!("https://{authority}/seed.bundle")).is_err(),
                "{authority}"
            );
        }
        assert!(parse_url("http://127.0.0.1:8080/seed.bundle", true).is_ok());
        assert!(parse_url("http://localhost/seed.bundle", true).is_err());
        assert!(validate("https://[::1]:4400/seed%2Ebundle").is_ok());
    }

    // upstream=t5750
    #[test]
    fn list_validates_every_uri_before_selection_and_orders_tokens() -> Result<(), Error> {
        let list = |records: &[&str]| {
            records
                .iter()
                .map(|record| record.as_bytes().to_vec())
                .collect::<Vec<_>>()
        };
        let valid = [
            "bundle.version=1",
            "bundle.mode=all",
            "bundle.heuristic=creationToken",
            "bundle.b.uri=https://cdn.test/new.bundle",
            "bundle.b.filter=blob:none",
            "bundle.b.creationToken=2",
            "bundle.a.uri=https://cdn.test/old.bundle",
            "bundle.a.filter=blob:none",
            "bundle.a.creationToken=1",
        ];
        let plan = parse_list(&list(&valid), Some(&Filter::BlobNone))?;
        assert!(plan.walk);
        assert_eq!(
            plan.entries
                .iter()
                .map(|entry| entry.token)
                .collect::<Vec<_>>(),
            [Some(2), Some(1)]
        );
        assert!(parse_list(&list(&valid), None)?.is_empty());
        for invalid in [
            ["bundle.version=2", valid[1], valid[3], valid[5]],
            [valid[0], "bundle.mode=unknown", valid[3], valid[5]],
            [
                valid[0],
                valid[2],
                valid[3],
                "bundle.b.creationToken=overflow",
            ],
            [valid[0], valid[2], valid[3], "bundle.b.filter=tree:1"],
            [
                valid[0],
                valid[1],
                "bundle.b.uri=file:///private.bundle",
                valid[4],
            ],
            [
                valid[0],
                valid[1],
                valid[3],
                "bundle.b.URI=https://cdn.test/other.bundle",
            ],
        ] {
            assert!(parse_list(&list(&invalid), None).is_err(), "{invalid:?}");
        }
        Ok(())
    }

    #[test]
    fn range_validators_require_strong_unambiguous_identity() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::DATE,
            HeaderValue::from_static("Sun, 01 Mar 2020 00:00:00 GMT"),
        );
        headers.insert(
            header::LAST_MODIFIED,
            HeaderValue::from_static("Sat, 29 Feb 2020 23:59:00 GMT"),
        );
        assert!(validator(&headers).is_some_and(|v| v.name == header::LAST_MODIFIED));
        headers.insert(
            header::LAST_MODIFIED,
            HeaderValue::from_static("Sat, 29 Feb 2020 23:59:01 GMT"),
        );
        assert!(validator(&headers).is_none());
        headers.insert(header::ETAG, HeaderValue::from_static("W/\"v1\""));
        assert!(validator(&headers).is_none());
        headers.insert(header::ETAG, HeaderValue::from_static("\"v1\""));
        assert!(validator(&headers).is_some_and(|v| v.name == header::ETAG));
        headers.append(header::ETAG, HeaderValue::from_static("\"v1\""));
        assert!(validator(&headers).is_none());
    }
}
