use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufReader, BufWriter, Read, Write},
    time::{Duration, Instant},
};

use rgit_kernel::{
    oid::{HashKind, Oid},
    pktline::{self, Header},
    refname::validate_refname,
    transport::capability_key_byte,
};

use super::{
    Cancellation, Error, RemoteRef, RemoteRefs, SshService as Service, SshSession,
    client::Connection,
    local::{FetchRequest, FetchedPack},
    shallow::{Boundaries, Depth},
    ssh::Ssh,
};

pub(super) const MAX_REFS: usize = 1_000_000;
pub(super) const AGENT: &[u8] = concat!("rgit/", env!("CARGO_PKG_VERSION")).as_bytes();
const MAX_CONTROL_BYTES: usize = 128 * 1024 * 1024;
pub(super) const FILTER_ERR: &[u8] = b"ERR malformed or unavailable partial clone filter\n";
pub(super) use crate::store::pack::MAX_STREAM_PACK;
// push and receive still materialize complete packs in memory.
pub(super) const MAX_PACK: usize = 512 * 1024 * 1024;
// A pipe or socket can hold many small packets. Read ahead so framing does not
// need separate system calls for a header and its payload.
const READ_AHEAD: usize = 256 * 1024;
// Coalesce small sideband packets. Larger payloads bypass this buffer.
const WRITE_BEHIND: usize = 256 * 1024;
// Do not depend on a peer or middlebox to keep an idle session for longer.
const MAX_IDLE: Duration = Duration::from_secs(15);

pub(super) enum Packet<'a> {
    Flush,
    Delimiter,
    End,
    Data(&'a [u8]),
}

pub(super) struct Reader<'a> {
    buffer: Vec<u8>,
    cancel: &'a Cancellation,
}

impl<'a> Reader<'a> {
    pub(super) fn new(cancel: &'a Cancellation) -> Self {
        Self {
            buffer: vec![0; pktline::MAX_PACKET - 4],
            cancel,
        }
    }

    pub(super) fn packet(&mut self, input: &mut (impl Read + ?Sized)) -> Result<Packet<'_>, Error> {
        self.packet_or_eof(input)?.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "missing Git packet").into()
        })
    }

    pub(super) fn packet_or_eof(
        &mut self,
        input: &mut (impl Read + ?Sized),
    ) -> Result<Option<Packet<'_>>, Error> {
        self.cancel.check()?;
        let mut prefix = [0; 4];
        loop {
            match input.read(&mut prefix[..1]) {
                Ok(0) => return Ok(None),
                Ok(_) => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        input.read_exact(&mut prefix[1..])?;
        #[cfg(test)]
        HEADER_BYTES.set(HEADER_BYTES.get() + prefix.len());
        Ok(Some(match pktline::header(prefix)? {
            Header::Flush => Packet::Flush,
            Header::Delimiter => Packet::Delimiter,
            Header::ResponseEnd => Packet::End,
            Header::Data(length) => {
                let data = &mut self.buffer[..length];
                input.read_exact(data)?;
                if data == FILTER_ERR {
                    return Err(Error::InvalidFilter);
                }
                if data.starts_with(b"ERR ") {
                    return Err(Error::Protocol("server reported a Git protocol error"));
                }
                Packet::Data(data)
            }
        }))
    }

    pub(super) fn lines(
        &mut self,
        input: &mut (impl Read + ?Sized),
    ) -> Result<Vec<Vec<u8>>, Error> {
        self.control_lines(input, true)
    }

    pub(super) fn raw_lines(
        &mut self,
        input: &mut (impl Read + ?Sized),
    ) -> Result<Vec<Vec<u8>>, Error> {
        self.control_lines(input, false)
    }

    fn control_lines(
        &mut self,
        input: &mut (impl Read + ?Sized),
        strip_lf: bool,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let mut lines = Vec::new();
        let mut size: usize = 0;
        loop {
            match self.packet(input)? {
                Packet::Data(data) => {
                    size = size.saturating_add(data.len());
                    if size > MAX_CONTROL_BYTES || lines.len() >= MAX_REFS {
                        return Err(Error::Protocol("Git control response exceeds limits"));
                    }
                    let data = if strip_lf {
                        data.strip_suffix(b"\n").unwrap_or(data)
                    } else {
                        data
                    };
                    lines.push(data.to_vec());
                }
                Packet::Flush => return Ok(lines),
                Packet::Delimiter | Packet::End => {
                    return Err(Error::Protocol("unexpected Git control packet"));
                }
            }
        }
    }
}

pub(super) fn format_name(hash: HashKind) -> &'static [u8] {
    match hash {
        HashKind::Sha1 => b"sha1",
        HashKind::Sha256 => b"sha256",
    }
}

fn hash_kind(name: &[u8]) -> Result<HashKind, Error> {
    match name {
        b"sha1" => Ok(HashKind::Sha1),
        b"sha256" => Ok(HashKind::Sha256),
        _ => Err(Error::Protocol("unsupported Git object format")),
    }
}

pub(super) fn id(hash: HashKind, hex: &[u8]) -> Result<Oid, Error> {
    Oid::from_hex(hex)
        .ok()
        .filter(|oid| oid.kind() == hash)
        .ok_or(Error::Protocol("invalid object ID for negotiated format"))
}

pub(super) fn ref_name(name: &[u8]) -> Result<(), Error> {
    if name == b"HEAD" || (name.starts_with(b"refs/") && validate_refname(name).is_ok()) {
        Ok(())
    } else {
        Err(Error::Protocol("invalid advertised reference name"))
    }
}

// gitprotocol-v2 encodes separators, percent and non-graphic bytes. Keep
// names and URLs as bytes, including during knownUrl comparison.
fn encode_field(value: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for &b in value {
        if b.is_ascii_graphic() && !matches!(b, b',' | b';' | b'%') {
            out.push(b);
        } else {
            const HEX: &[u8] = b"0123456789abcdef";
            out.extend_from_slice(&[b'%', HEX[(b >> 4) as usize], HEX[(b & 15) as usize]]);
        }
    }
    out
}

fn decode_field(mut value: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    while let Some((&b, tail)) = value.split_first() {
        value = tail;
        let byte = if b == b'%' {
            let (digits, rest) = tail.split_at_checked(2)?;
            value = rest;
            if !digits.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?
        } else if b.is_ascii_graphic() {
            b
        } else {
            return None;
        };
        if byte.is_ascii_control() {
            return None;
        }
        out.push(byte);
    }
    (!out.is_empty()).then_some(out)
}

#[derive(Default)]
struct Promisor<'a> {
    enabled: bool,
    position: Option<usize>,
    url: Option<&'a [u8]>,
    filter: Option<&'a [u8]>,
    token: Option<&'a [u8]>,
}

fn configured_promisors<'a>(
    entries: impl Iterator<Item = &'a crate::store::config::Entry>,
) -> Result<BTreeMap<&'a [u8], Promisor<'a>>, Error> {
    let mut remotes = BTreeMap::<_, Promisor>::new();
    let mut partial = None;
    for (position, entry) in entries.enumerate() {
        let value = entry.value.as_deref().filter(|v| !v.is_empty());
        if entry.section.as_ref() == b"extensions"
            && entry.name == b"partialclone"
            && entry.subsection.is_none()
        {
            partial = value;
        }
        if entry.section.as_ref() != b"remote" {
            continue;
        }
        let Some(name) = entry.subsection.as_deref() else {
            continue;
        };
        let remote = remotes.entry(name).or_default();
        match entry.name.as_slice() {
            b"promisor" => remote.enabled = entry.boolean()?,
            b"url" => remote.url = value,
            b"partialclonefilter" => remote.filter = value,
            b"token" => remote.token = value,
            _ => {}
        }
        if remote.enabled || remote.filter.is_some() {
            remote.position.get_or_insert(position);
        }
    }
    remotes.retain(|&name, r| {
        (r.enabled || r.filter.is_some() || partial == Some(name))
            && r.url.is_some()
            && validate_refname(&[b"refs/remotes/".as_slice(), name, b"/HEAD"].concat()).is_ok()
    });
    if let Some(name) = partial
        && let Some(remote) = remotes.get_mut(name)
    {
        remote.position = Some(usize::MAX);
    }
    Ok(remotes)
}

#[derive(Default)]
pub(super) struct AdvertisedPromisors {
    pub names: BTreeSet<Vec<u8>>,
    pub fields: Vec<u8>,
}

pub(super) fn advertise_promisors(repo: &super::Repository) -> Result<AdvertisedPromisors, Error> {
    let mut records = AdvertisedPromisors::default();
    let enabled = match repo.config_bool("uploadpack.advertisepromisorremote")? {
        Some(value) => value,
        None => repo.config_bool("promisor.advertise")?.unwrap_or(false),
    };
    if !enabled {
        return Ok(records);
    }
    let fields = repo
        .config_value("promisor.advertisefields")
        .or_else(|| repo.config_value("promisor.sendfields"))
        .unwrap_or_default();
    // Preserve the order in which remotes were marked as promisors,
    // with the partial clone's default remote last.
    let mut remotes: Vec<_> = configured_promisors(super::configuration(repo))?
        .into_iter()
        .collect();
    remotes.sort_by_key(|(_, r)| r.position);
    for (name, remote) in remotes {
        let name = encode_field(name);
        let mut record = [
            b"name=".as_slice(),
            &name,
            b",url=",
            &encode_field(remote.url.unwrap_or_default()),
        ]
        .concat();
        for (field, value) in [
            (b"partialCloneFilter".as_slice(), remote.filter),
            (b"token", remote.token),
        ] {
            if let Some(value) = value
                && fields
                    .split(|b| b.is_ascii_whitespace() || *b == b',')
                    .any(|f| f.eq_ignore_ascii_case(field))
            {
                record.extend_from_slice(&[b",", field, b"=", &encode_field(value)].concat());
            }
        }
        if !records.fields.is_empty() {
            records.fields.push(b';');
        }
        records.fields.extend(record);
        records.names.insert(name);
    }
    Ok(records)
}

#[derive(Default)]
pub(super) enum PromisorPolicy {
    #[default]
    None,
    Known {
        urls: BTreeMap<Vec<u8>, Vec<u8>>,
        check_url: bool,
    },
    All,
}

impl PromisorPolicy {
    pub(super) fn load(
        repo: Option<&super::Repository>,
        options: &super::Options,
    ) -> Result<Self, Error> {
        let stack = super::config_stack(repo, options)?;
        let entries: Vec<_> = match &stack {
            Some(stack) => stack.iter().map(|s| &s.entry).collect(),
            None => repo.into_iter().flat_map(super::configuration).collect(),
        };
        let mode = entries
            .iter()
            .rev()
            .find(|e| {
                e.section.as_ref() == b"promisor"
                    && e.subsection.is_none()
                    && e.name == b"acceptfromserver"
            })
            .and_then(|e| e.value.as_deref())
            .unwrap_or_default();
        match mode.to_ascii_lowercase().as_slice() {
            b"all" => Ok(Self::All),
            b"knownname" | b"knownurl" => Ok(Self::Known {
                urls: configured_promisors(entries.into_iter())?
                    .into_iter()
                    .filter_map(|(name, r)| Some((name.to_vec(), r.url?.to_vec())))
                    .collect(),
                check_url: mode.eq_ignore_ascii_case(b"knownurl"),
            }),
            _ => Ok(Self::None),
        }
    }

    // Only echo names. The peer never supplies local endpoints or config.
    fn accepted(&self, records: &[u8]) -> Option<Vec<u8>> {
        if matches!(self, Self::None) {
            return None;
        }
        let mut names = BTreeSet::new();
        let mut accepted = Vec::new();
        for record in records.split(|&b| b == b';') {
            let mut fields = record.split(|&b| b == b',');
            let name = decode_field(fields.next()?.strip_prefix(b"name=")?)?;
            let url = decode_field(fields.next()?.strip_prefix(b"url=")?)?;
            validate_refname(&[b"refs/remotes/".as_slice(), &name, b"/HEAD"].concat()).ok()?;
            if !names.insert(name.clone()) {
                return None;
            }
            let mut keys = BTreeSet::from([b"name".as_slice(), b"url"]);
            for field in fields {
                let mut parts = field.splitn(2, |&b| b == b'=');
                let key = parts.next()?;
                if key.is_empty() || !keys.insert(key) {
                    return None;
                }
                decode_field(parts.next()?)?;
            }
            let trust = match self {
                Self::None => false,
                Self::Known { urls, check_url } => urls
                    .get(&name)
                    .is_some_and(|local| !check_url || *local == url),
                Self::All => true,
            };
            if trust {
                accepted.push(encode_field(&name));
            }
        }
        (!accepted.is_empty()).then(|| accepted.join(&b';'))
    }
}

#[derive(Clone)]
struct Capabilities {
    ref_in_want: bool,
    accepted: Option<Vec<u8>>,
    hash: HashKind,
    advertise_hash: bool,
    agent: bool,
    server_option: bool,
    wait_for_done: bool,
    ls_refs: bool,
    unborn: bool,
    fetch: bool,
    shallow: bool,
    filter: bool,
    bundle_uri: bool,
}

fn upload_advertisement(
    policy: &PromisorPolicy,
    read: &mut Reader<'_>,
    input: &mut (impl Read + ?Sized),
    http: bool,
) -> Result<Advertisement, Error> {
    let mut lines = read.lines(input)?;
    if http && lines.as_slice() == [b"# service=git-upload-pack".to_vec()] {
        lines = read.lines(input)?;
    }
    if lines.first().map(Vec::as_slice) == Some(b"version 2") {
        v2_capabilities(&lines, policy).map(Advertisement::V2)
    } else {
        legacy_advertisement(&lines).map(Advertisement::V0)
    }
}

fn v2_capabilities(lines: &[Vec<u8>], policy: &PromisorPolicy) -> Result<Capabilities, Error> {
    if lines.first().map(Vec::as_slice) != Some(b"version 2") {
        return Err(Error::Protocol("server did not offer Git protocol v2"));
    }
    let mut result = Capabilities {
        ref_in_want: false,
        accepted: None,
        hash: HashKind::Sha1,
        advertise_hash: false,
        agent: false,
        server_option: false,
        wait_for_done: false,
        ls_refs: false,
        unborn: false,
        fetch: false,
        shallow: false,
        filter: false,
        bundle_uri: false,
    };
    let mut keys = BTreeSet::new();
    for line in &lines[1..] {
        let mut parts = line.splitn(2, |&byte| byte == b'=');
        let key = parts.next().unwrap_or_default();
        let value = parts.next().unwrap_or_default();
        if key.is_empty() || !key.iter().copied().all(capability_key_byte) {
            return Err(Error::Protocol("invalid Git capability name"));
        }
        if !keys.insert(key) {
            return Err(Error::Protocol("duplicate Git capability"));
        }
        match key {
            b"ls-refs" => {
                result.ls_refs = true;
                result.unborn = value.split(|&b| b == b' ').any(|item| item == b"unborn");
            }
            b"fetch" => {
                result.fetch = true;
                result.ref_in_want = value
                    .split(|&b| b == b' ')
                    .any(|item| item == b"ref-in-want");
                result.shallow = value.split(|&b| b == b' ').any(|item| item == b"shallow");
                result.filter = value.split(|&b| b == b' ').any(|item| item == b"filter");
                result.wait_for_done = value
                    .split(|&b| b == b' ')
                    .any(|item| item == b"wait-for-done");
            }
            b"agent" => result.agent = true,
            b"server-option" => result.server_option = true,
            b"promisor-remote" => result.accepted = policy.accepted(value),
            b"bundle-uri" => result.bundle_uri = true,
            b"object-format" => {
                result.hash = hash_kind(value)?;
                result.advertise_hash = true;
            }
            _ => {} // Unrequested optional capabilities do not affect the response grammar.
        }
    }
    Ok(result)
}

fn command(cap: &Capabilities, name: &[u8], options: &[Vec<u8>]) -> Result<Vec<u8>, Error> {
    if !options.is_empty() && !cap.server_option {
        return Err(Error::Protocol("remote does not support server options"));
    }
    let mut request = Vec::new();
    pktline::append(&mut request, &[b"command=", name, b"\n"].concat())?;
    if cap.advertise_hash {
        pktline::append(
            &mut request,
            &[b"object-format=", format_name(cap.hash), b"\n"].concat(),
        )?;
    }
    if cap.agent {
        pktline::append(&mut request, &[b"agent=", AGENT, b"\n"].concat())?;
    }
    if let Some(names) = &cap.accepted {
        pktline::append(
            &mut request,
            &[b"promisor-remote=".as_slice(), names, b"\n"].concat(),
        )?;
    }
    for value in options {
        pktline::append(
            &mut request,
            &[b"server-option=", value.as_slice(), b"\n"].concat(),
        )?;
    }
    request.extend_from_slice(b"0001");
    Ok(request)
}

fn ls_request(cap: &Capabilities, filter: bool, options: &[Vec<u8>]) -> Result<Vec<u8>, Error> {
    if filter && (!cap.fetch || !cap.filter) {
        return Err(Error::FilterUnsupported);
    }
    if !cap.ls_refs {
        return Err(Error::Protocol("server omitted ls-refs capability"));
    }
    let mut request = command(cap, b"ls-refs", options)?;
    pktline::append(&mut request, b"peel\n")?;
    pktline::append(&mut request, b"symrefs\n")?;
    if cap.unborn {
        pktline::append(&mut request, b"unborn\n")?;
    }
    request.extend_from_slice(b"0000");
    Ok(request)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Protocol {
    Legacy,
    V2 {
        ref_in_want: bool,
        wait_for_done: bool,
    },
}

enum Upload<T> {
    Complete(T),
    Request(Advertisement, Vec<u8>),
}

/// A v2 upload service between commands. No request is outstanding and the
/// capabilities were validated when the session opened.
pub(super) struct Idle {
    session: Live,
    capabilities: Capabilities,
    since: Instant,
}

/// Ends the v2 dialog in order when an idle session is no longer needed.
/// A session that fails during a command is dropped directly, which aborts it.
struct Live(Option<BufReader<Box<dyn SshSession>>>);

impl Live {
    fn close(&mut self) -> std::io::Result<()> {
        let Some(mut stream) = self.0.take() else {
            return Ok(());
        };
        stream.get_mut().write_all(b"0000")?;
        stream.into_inner().finish()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        // Only an operation that already failed drops an idle session.
        let _ = self.close();
    }
}

impl Idle {
    /// Close the session and report the SSH client's exit status.
    pub(super) fn finish(mut self) -> Result<(), Error> {
        Ok(self.session.close()?)
    }
}

/// Whether another command may follow on the same connection.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    Command,
    Close,
}

/// Run one upload-pack command. HTTP is stateless. An external SSH session
/// carries successive v2 commands, so discovery, bundle lists, negotiation and
/// fetch authenticate once. Legacy peers and git:// use a fresh service.
fn upload<T>(
    conn: &mut Connection<'_>,
    policy: &PromisorPolicy,
    next: Next,
    prepare: impl FnOnce(Advertisement) -> Result<Upload<T>, Error>,
    receive: impl FnOnce(Advertisement, &mut Reader<'_>, &mut dyn Read) -> Result<T, Error>,
) -> Result<T, Error> {
    let mut reader = Reader::new(conn.cancel());
    match conn {
        Connection::Ssh(ssh) => ssh_upload(ssh, &mut reader, policy, next, prepare, receive),
        Connection::Daemon(daemon) => daemon.session(Service::Upload, |stream| {
            stream_upload(stream, &mut reader, policy, prepare, receive)
        }),
        Connection::Http(http) => {
            let discovery = http.request(Service::Upload, None)?;
            let mut discovery = BufReader::with_capacity(READ_AHEAD, discovery);
            let ad = upload_advertisement(policy, &mut reader, &mut discovery, true)?;
            http_end(&mut discovery)?;
            match prepare(ad)? {
                Upload::Complete(result) => Ok(result),
                Upload::Request(ad, request) => {
                    let response = http.request(Service::Upload, Some(&request))?;
                    let mut response = BufReader::with_capacity(READ_AHEAD, response);
                    let result = receive(ad, &mut reader, &mut response)?;
                    http_end(&mut response)?;
                    Ok(result)
                }
            }
        }
    }
}

fn ssh_upload<T>(
    ssh: &mut Ssh<'_>,
    reader: &mut Reader<'_>,
    policy: &PromisorPolicy,
    next: Next,
    prepare: impl FnOnce(Advertisement) -> Result<Upload<T>, Error>,
    receive: impl FnOnce(Advertisement, &mut Reader<'_>, &mut dyn Read) -> Result<T, Error>,
) -> Result<T, Error> {
    reader.cancel.check()?;
    let resumed = match ssh.idle.take() {
        Some(mut idle) if idle.since.elapsed() < MAX_IDLE => idle
            .session
            .0
            .take()
            .map(|stream| (stream, idle.capabilities)),
        // Its responses can still lead to a local write, so check its status.
        Some(stale) => {
            stale.finish()?;
            None
        }
        None => None,
    };
    let (mut stream, ad) = if let Some((stream, capabilities)) = resumed {
        (stream, Advertisement::V2(capabilities))
    } else {
        let Some(stream) = ssh.open(Service::Upload)? else {
            let result = ssh.session(Service::Upload, |stream| {
                stream_upload(stream, reader, policy, prepare, receive)
            });
            if next == Next::Close {
                ssh.disconnect();
            }
            return result;
        };
        let mut stream = BufReader::with_capacity(READ_AHEAD, stream);
        let ad = upload_advertisement(policy, reader, &mut stream, false)?;
        (stream, ad)
    };
    let (result, idle) = converse(&mut stream, reader, ad, next, prepare, receive)?;
    match idle {
        Some(capabilities) => {
            ssh.idle = Some(Idle {
                session: Live(Some(stream)),
                capabilities,
                since: Instant::now(),
            });
        }
        None => stream.into_inner().finish()?,
    }
    Ok(result)
}

fn stream_upload<T>(
    stream: &mut (impl Read + Write + ?Sized),
    reader: &mut Reader<'_>,
    policy: &PromisorPolicy,
    prepare: impl FnOnce(Advertisement) -> Result<Upload<T>, Error>,
    receive: impl FnOnce(Advertisement, &mut Reader<'_>, &mut dyn Read) -> Result<T, Error>,
) -> Result<T, Error> {
    let mut stream = BufReader::with_capacity(READ_AHEAD, stream);
    let ad = upload_advertisement(policy, reader, &mut stream, false)?;
    let (result, _) = converse(&mut stream, reader, ad, Next::Close, prepare, receive)?;
    Ok(result)
}

/// Negotiate before sending any request. Return the capabilities when the
/// session remains open for another command. Only v2 permits that.
fn converse<T, S: Read + Write>(
    stream: &mut BufReader<S>,
    reader: &mut Reader<'_>,
    ad: Advertisement,
    next: Next,
    prepare: impl FnOnce(Advertisement) -> Result<Upload<T>, Error>,
    receive: impl FnOnce(Advertisement, &mut Reader<'_>, &mut dyn Read) -> Result<T, Error>,
) -> Result<(T, Option<Capabilities>), Error> {
    let (v2, idle) = match &ad {
        Advertisement::V2(cap) => (true, (next == Next::Command).then(|| cap.clone())),
        Advertisement::V0(_) => (false, None),
    };
    let (result, open) = match prepare(ad) {
        Ok(Upload::Request(ad, request)) => {
            stream.get_mut().write_all(&request)?;
            (receive(ad, reader, stream)?, v2)
        }
        Ok(Upload::Complete(result)) => (result, true),
        Err(error) => {
            let _ = stream.get_mut().write_all(b"0000");
            return Err(error);
        }
    };
    if open && idle.is_none() {
        stream.get_mut().write_all(b"0000")?;
    }
    Ok((result, idle))
}

pub(super) fn ls_refs(
    conn: &mut Connection<'_>,
    filter: bool,
    policy: &PromisorPolicy,
) -> Result<(RemoteRefs, Protocol), Error> {
    let options = conn.server_options();
    upload(
        conn,
        policy,
        Next::Command,
        |ad| match ad {
            Advertisement::V2(ref cap) => {
                let request = ls_request(cap, filter, options)?;
                Ok(Upload::Request(ad, request))
            }
            Advertisement::V0(legacy) => {
                if filter {
                    return Err(Error::FilterUnsupported);
                }
                if !options.is_empty() {
                    return Err(Error::Protocol("remote does not support server options"));
                }
                Ok(Upload::Complete((legacy.refs, Protocol::Legacy)))
            }
        },
        |ad, reader, stream| {
            let Advertisement::V2(cap) = ad else {
                return Err(Error::Protocol("ls-refs requires Git protocol v2"));
            };
            Ok((
                parse_ls_refs(&cap, &reader.lines(stream)?)?,
                Protocol::V2 {
                    ref_in_want: cap.ref_in_want,
                    wait_for_done: cap.wait_for_done,
                },
            ))
        },
    )
}

fn parse_ls_refs(cap: &Capabilities, lines: &[Vec<u8>]) -> Result<RemoteRefs, Error> {
    let mut refs = BTreeMap::new();
    for line in lines {
        let mut words = line.split(|&byte| byte == b' ');
        let raw_id = words
            .next()
            .ok_or(Error::Protocol("missing advertised object ID"))?;
        let name = words
            .next()
            .ok_or(Error::Protocol("missing advertised reference name"))?;
        ref_name(name)?;
        let mut reference = RemoteRef {
            name: name.to_vec(),
            id: if raw_id == b"unborn" {
                None
            } else {
                Some(id(cap.hash, raw_id)?.into())
            },
            symref_target: None,
            peeled: None,
        };
        for word in words {
            if let Some(target) = word.strip_prefix(b"symref-target:") {
                ref_name(target)?;
                if reference.symref_target.replace(target.to_vec()).is_some() {
                    return Err(Error::Protocol("duplicate symref target"));
                }
            } else if let Some(peeled) = word.strip_prefix(b"peeled:")
                && reference
                    .peeled
                    .replace(id(cap.hash, peeled)?.into())
                    .is_some()
            {
                return Err(Error::Protocol("duplicate peeled object ID"));
            }
        }
        if reference.id.is_none()
            && (name != b"HEAD" || reference.symref_target.is_none() || reference.peeled.is_some())
        {
            return Err(Error::Protocol("invalid unborn reference"));
        }
        if refs.insert(name, reference).is_some() {
            return Err(Error::Protocol("duplicate advertised reference"));
        }
    }
    Ok(RemoteRefs {
        object_format: cap.hash,
        refs: refs.into_values().collect(),
    })
}

pub(super) fn bundle_uris(
    conn: &mut Connection<'_>,
    policy: &PromisorPolicy,
) -> Result<Vec<Vec<u8>>, Error> {
    let options = conn.server_options();
    upload(
        conn,
        policy,
        Next::Command,
        |ad| {
            if let Advertisement::V2(cap) = &ad
                && cap.bundle_uri
            {
                let mut request = command(cap, b"bundle-uri", options)?;
                request.extend_from_slice(b"0000");
                return Ok(Upload::Request(ad, request));
            }
            Ok(Upload::Complete(Vec::new()))
        },
        |_, reader, stream| reader.lines(stream),
    )
}

fn named_wants<'a>(cap: &Capabilities, plan: &FetchRequest<'a>) -> BTreeMap<&'a [u8], Oid> {
    plan.named
        .iter()
        .filter(|r| cap.ref_in_want && !r.name.is_empty())
        .filter_map(|r| Some((r.name.as_slice(), r.id?.oid())))
        .collect()
}

fn fetch_request(
    cap: &Capabilities,
    plan: &FetchRequest<'_>,
    include_tag: bool,
    options: &[Vec<u8>],
    done: bool,
) -> Result<Vec<u8>, Error> {
    let FetchRequest {
        named: _,
        hash,
        wants,
        previous,
        depth,
        filter,
        haves,
    } = *plan;
    if !cap.fetch || cap.hash != hash {
        return Err(Error::Protocol(
            "server changed fetch capability or object format",
        ));
    }
    let mut request = command(cap, b"fetch", options)?;
    if cap.wait_for_done {
        pktline::append(&mut request, b"wait-for-done\n")?;
    }
    if !haves.is_empty() {
        pktline::append(&mut request, b"thin-pack\n")?;
    }
    pktline::append(&mut request, b"no-progress\n")?;
    pktline::append(&mut request, b"ofs-delta\n")?;
    if include_tag {
        pktline::append(&mut request, b"include-tag\n")?;
    }
    if (depth != Depth::Keep || !previous.is_empty()) && !cap.shallow {
        return Err(Error::Protocol("remote does not support shallow fetch"));
    }
    for oid in previous {
        let hex = oid.to_hex().map_err(crate::Error::from)?;
        pktline::append(&mut request, &[b"shallow ", hex.as_slice(), b"\n"].concat())?;
    }
    match depth {
        Depth::Keep => {}
        Depth::Limit(limit) | Depth::Relative(limit) => {
            pktline::append(&mut request, format!("deepen {limit}\n").as_bytes())?;
            if matches!(depth, Depth::Relative(_)) {
                pktline::append(&mut request, b"deepen-relative\n")?;
            }
        }
        Depth::Complete => {
            pktline::append(&mut request, b"deepen 2147483647\n")?;
        }
        Depth::Cut(cut) => {
            if let Some(since) = cut.since {
                pktline::append(&mut request, format!("deepen-since {since}\n").as_bytes())?;
            }
            for &rev in cut.exclude {
                pktline::append(&mut request, &[b"deepen-not ", rev, b"\n"].concat())?;
            }
        }
    }
    if let Some(filter) = filter {
        if !cap.filter {
            return Err(Error::FilterUnsupported);
        }
        pktline::append(
            &mut request,
            &[b"filter ".as_slice(), &filter.spec(), b"\n"].concat(),
        )?;
    }
    let named = named_wants(cap, plan);
    for name in named.keys() {
        ref_name(name)?;
        pktline::append(
            &mut request,
            &[b"want-ref ".as_slice(), *name, b"\n"].concat(),
        )?;
    }
    let covered = named.into_values().collect::<BTreeSet<_>>();
    for oid in wants.difference(&covered) {
        let hex = oid.to_hex().map_err(crate::Error::from)?;
        pktline::append(&mut request, &[b"want ", hex.as_slice(), b"\n"].concat())?;
    }
    for oid in haves {
        let hex = oid.to_hex().map_err(crate::Error::from)?;
        pktline::append(&mut request, &[b"have ", hex.as_slice(), b"\n"].concat())?;
    }
    if done {
        pktline::append(&mut request, b"done\n")?;
    }
    request.extend_from_slice(b"0000");
    Ok(request)
}

pub(super) fn fetch(
    conn: &mut Connection<'_>,
    policy: &PromisorPolicy,
    discovery: Option<Protocol>,
    plan: &FetchRequest<'_>,
    include_tag: bool,
    out: &mut (impl Write + ?Sized),
) -> Result<FetchedPack, Error> {
    // Stateless rounds repeat the wants and the cumulative offered set.
    // wait-for-done guarantees that a probe cannot start a pack response.
    let options = conn.server_options();
    let mut negotiated = None;
    if matches!(
        discovery,
        Some(Protocol::V2 {
            wait_for_done: true,
            ..
        })
    ) && plan.haves.len() > 32
    {
        for limit in [32, 128, 256] {
            if limit >= plan.haves.len() {
                break;
            }
            let offered = plan.haves.iter().take(limit).copied().collect();
            let probe = FetchRequest {
                haves: &offered,
                ..*plan
            };
            let ready = upload(
                conn,
                policy,
                Next::Command,
                |ad| {
                    let Advertisement::V2(cap) = &ad else {
                        return Err(Error::Protocol("server changed negotiation protocol"));
                    };
                    if !cap.wait_for_done {
                        return Ok(Upload::Complete(None));
                    }
                    let request = fetch_request(cap, &probe, include_tag, options, false)?;
                    Ok(Upload::Request(ad, request))
                },
                |_, reader, input| acknowledgments(reader, input, plan.hash, &offered).map(Some),
            )?;
            match ready {
                Some(true) => {
                    negotiated = Some(offered);
                    break;
                }
                Some(false) => {}
                None => break,
            }
        }
    }
    // Stateless services need the cumulative offer that earned ready again
    // with done. Do not expand it with unprobed history.
    let plan = &FetchRequest {
        haves: negotiated.as_ref().unwrap_or(plan.haves),
        ..*plan
    };
    let boundaries = upload(
        conn,
        policy,
        Next::Close,
        |ad| {
            if matches!(
                discovery,
                Some(Protocol::V2 {
                    ref_in_want: true,
                    ..
                })
            ) && !plan.named.is_empty()
                && !matches!(&ad, Advertisement::V2(cap) if cap.ref_in_want)
            {
                return Err(Error::Protocol("server lost Git protocol v2 ref-in-want"));
            }
            let request = match &ad {
                Advertisement::V2(cap) => fetch_request(cap, plan, include_tag, options, true)?,
                Advertisement::V0(legacy) => {
                    legacy_fetch_request(legacy, plan, include_tag, options)?
                }
            };
            Ok(Upload::Request(ad, request))
        },
        |ad, reader, stream| match ad {
            Advertisement::V2(cap) => fetch_response(reader, stream, out, &cap, plan),
            Advertisement::V0(legacy) => {
                legacy_fetch_response(reader, stream, out, &legacy, plan)?;
                Ok(plan.previous.clone())
            }
        },
    )?;
    Ok(FetchedPack {
        boundaries,
        negotiated,
        index: None,
    })
}

fn acknowledgments(
    reader: &mut Reader<'_>,
    input: &mut (impl Read + ?Sized),
    hash: HashKind,
    offered: &BTreeSet<Oid>,
) -> Result<bool, Error> {
    if !matches!(
        reader.packet(input)?,
        Packet::Data(b"acknowledgments\n" | b"acknowledgments")
    ) {
        return Err(Error::Protocol("missing acknowledgment section"));
    }
    let mut seen = BTreeSet::new();
    let mut nak = false;
    let mut ready = false;
    loop {
        match reader.packet(input)? {
            Packet::Flush if nak || ready || !seen.is_empty() => return Ok(ready),
            Packet::Data(line) if !ready => match line.strip_suffix(b"\n").unwrap_or(line) {
                b"NAK" if !nak && seen.is_empty() => nak = true,
                b"ready" if !nak => ready = true,
                line if !nak && line.starts_with(b"ACK ") => {
                    let oid = id(hash, &line[4..])?;
                    if !offered.contains(&oid) || !seen.insert(oid) {
                        return Err(Error::Protocol("unexpected negotiation acknowledgment"));
                    }
                }
                _ => return Err(Error::Protocol("invalid negotiation acknowledgment")),
            },
            _ => return Err(Error::Protocol("incomplete negotiation acknowledgment")),
        }
    }
}

fn fetch_response(
    reader: &mut Reader<'_>,
    input: &mut (impl Read + ?Sized),
    out: &mut (impl Write + ?Sized),
    cap: &Capabilities,
    plan: &FetchRequest<'_>,
) -> Result<Boundaries, Error> {
    let mut next = plan.previous.clone();
    let mut section = reader.packet(input)?;
    if matches!(section, Packet::Data(b"shallow-info\n" | b"shallow-info")) && cap.shallow {
        let mut seen = BTreeSet::new();
        loop {
            let data = match reader.packet(input)? {
                Packet::Delimiter => break,
                Packet::Data(data) => data.strip_suffix(b"\n").unwrap_or(data),
                Packet::Flush | Packet::End => {
                    return Err(Error::Protocol("incomplete shallow-info section"));
                }
            };
            let (hex, add) = if let Some(hex) = data.strip_prefix(b"shallow ") {
                (hex, true)
            } else if let Some(hex) = data.strip_prefix(b"unshallow ") {
                (hex, false)
            } else {
                return Err(Error::Protocol("invalid shallow-info record"));
            };
            let oid = id(cap.hash, hex)?;
            if oid.as_bytes().iter().all(|&byte| byte == 0)
                || !seen.insert(oid)
                || seen.len() > MAX_REFS
                || (!add && !next.remove(&oid))
            {
                return Err(Error::Protocol("invalid or excessive shallow-info records"));
            }
            if add {
                next.insert(oid);
            }
        }
        section = reader.packet(input)?;
    }
    let mut expected = named_wants(cap, plan);
    if !expected.is_empty() {
        if !matches!(section, Packet::Data(b"wanted-refs\n" | b"wanted-refs")) {
            return Err(Error::Protocol("missing wanted-refs section"));
        }
        loop {
            let data = match reader.packet(input)? {
                Packet::Delimiter if expected.is_empty() => break,
                Packet::Data(data) => data.strip_suffix(b"\n").unwrap_or(data),
                Packet::Flush | Packet::Delimiter | Packet::End => {
                    return Err(Error::Protocol("incomplete wanted-refs section"));
                }
            };
            // The update plan and connectivity checks are pinned to ls-refs.
            // Never publish a stale plan when another replica serves the pack.
            let mut parts = data.splitn(2, |&b| b == b' ');
            let oid = id(cap.hash, parts.next().unwrap_or_default())?;
            if parts.next().and_then(|name| expected.remove(name)) != Some(oid) {
                return Err(Error::Protocol("unexpected or changed wanted ref"));
            }
        }
        section = reader.packet(input)?;
    }
    if !matches!(section, Packet::Data(b"packfile\n" | b"packfile")) {
        return Err(Error::Protocol("expected Git v2 packfile section"));
    }
    sideband_pack(reader, input, out)?;
    Ok(next)
}

/// Copy band 1 of a side-band-64k pack stream until its final flush.
fn sideband_pack(
    reader: &mut Reader<'_>,
    input: &mut (impl Read + ?Sized),
    out: &mut (impl Write + ?Sized),
) -> Result<(), Error> {
    let mut out = BufWriter::with_capacity(WRITE_BEHIND, out);
    let mut total = 0;
    let mut wire_bytes = 0;
    loop {
        match reader.packet(input)? {
            Packet::Data(data) => {
                wire_bytes += data.len() as u64 + 4;
                if wire_bytes > MAX_STREAM_PACK + MAX_CONTROL_BYTES as u64 {
                    return Err(Error::Protocol("fetch response exceeds size limit"));
                }
                match data {
                    [1, bytes @ ..] => {
                        total += bytes.len() as u64;
                        if total > MAX_STREAM_PACK {
                            return Err(Error::Protocol("fetched pack exceeds size limit"));
                        }
                        out.write_all(bytes)?;
                    }
                    [2, ..] => {}
                    [3, ..] => return Err(Error::Protocol("remote failed to produce pack")),
                    _ => return Err(Error::Protocol("invalid pack sideband")),
                }
            }
            Packet::Flush if total != 0 => return Ok(out.flush()?),
            Packet::Flush | Packet::Delimiter | Packet::End => {
                return Err(Error::Protocol("incomplete Git pack response"));
            }
        }
    }
}

fn http_end(input: &mut impl Read) -> Result<(), Error> {
    let mut trailer = [0; 4];
    let prefix = input.read(&mut trailer[..1])?;
    if prefix == 0 {
        return Ok(());
    }
    input.read_exact(&mut trailer[1..])?;
    if matches!(pktline::header(trailer)?, Header::ResponseEnd)
        && input.read(&mut trailer[..1])? == 0
    {
        Ok(())
    } else {
        Err(Error::Protocol("unexpected HTTP response trailer"))
    }
}

pub(super) struct ReceiveAdvertisement {
    pub(super) hash: HashKind,
    pub(super) refs: Vec<RemoteRef>,
    pub(super) hash_advertised: bool,
    pub(super) delete_refs: bool,
    pub(super) ofs_delta: bool,
    pub(super) agent: bool,
    pub(super) push_options: bool,
    pub(super) push_cert: bool,
    pub(super) atomic: bool,
}

pub(super) struct ReceiveUpdate {
    pub(super) name: Vec<u8>,
    pub(super) old: Oid,
    pub(super) new: Oid,
}

fn receive_advertisement(
    read: &mut Reader<'_>,
    input: &mut (impl Read + ?Sized),
    http: bool,
) -> Result<ReceiveAdvertisement, Error> {
    let mut lines = read.lines(input)?;
    if http {
        if lines.as_slice() != [b"# service=git-receive-pack".to_vec()] {
            return Err(Error::Protocol("expected receive-pack advertisement"));
        }
        lines = read.lines(input)?;
    }
    if lines.first().is_some_and(|line| line == b"version 1") {
        lines.remove(0);
    }
    let first = lines
        .first_mut()
        .ok_or(Error::Protocol("empty receive-pack advertisement"))?;
    let separator = first
        .iter()
        .position(|&byte| byte == 0)
        .ok_or(Error::Protocol("receive-pack omitted capabilities"))?;
    let capabilities = first.split_off(separator + 1);
    first.pop();
    let mut hash_advertised = false;
    let mut hash = HashKind::Sha1;
    let mut report = false;
    let mut delete_refs = false;
    let mut ofs_delta = false;
    let mut agent = false;
    let mut push_options = false;
    let mut push_cert = false;
    let mut atomic = false;
    for cap in capabilities.split(|&byte| byte == b' ') {
        if let Some(value) = cap.strip_prefix(b"object-format=") {
            if hash_advertised {
                return Err(Error::Protocol("duplicate receive-pack object format"));
            }
            hash = hash_kind(value)?;
            hash_advertised = true;
        }
        report |= cap == b"report-status";
        delete_refs |= cap == b"delete-refs";
        ofs_delta |= cap == b"ofs-delta";
        agent |= cap.starts_with(b"agent=");
        push_options |= cap == b"push-options";
        push_cert |= cap == b"push-cert" || cap.starts_with(b"push-cert=");
        atomic |= cap == b"atomic";
    }
    if !report {
        return Err(Error::Protocol("receive-pack requires report-status"));
    }
    let mut refs = BTreeMap::new();
    for line in lines {
        if let Some(hex) = line.strip_prefix(b"shallow ") {
            id(hash, hex)?;
            continue;
        }
        let space = line
            .iter()
            .position(|&byte| byte == b' ')
            .ok_or(Error::Protocol("receive-pack reference record"))?;
        let name = &line[space + 1..];
        let oid = id(hash, &line[..space])?;
        if name == b"capabilities^{}" && oid.as_bytes().iter().all(|&byte| byte == 0) {
            continue;
        }
        if name.ends_with(b"^{}") || name.starts_with(b".have") {
            continue;
        }
        ref_name(name)?;
        if refs
            .insert(
                name.to_vec(),
                RemoteRef {
                    name: name.to_vec(),
                    id: Some(oid.into()),
                    symref_target: None,
                    peeled: None,
                },
            )
            .is_some()
        {
            return Err(Error::Protocol("duplicate receive-pack reference"));
        }
    }
    Ok(ReceiveAdvertisement {
        hash,
        refs: refs.into_values().collect(),
        hash_advertised,
        delete_refs,
        ofs_delta,
        agent,
        push_options,
        push_cert,
        atomic,
    })
}

pub(super) fn push<T>(
    connection: &mut Connection<'_>,
    boundaries: &Boundaries,
    options: &[Vec<u8>],
    atomic: bool,
    prepare: impl FnOnce(&ReceiveAdvertisement) -> Result<(Vec<ReceiveUpdate>, Vec<u8>, T), Error>,
) -> Result<(Acknowledgments, T), Error> {
    let mut reader = Reader::new(connection.cancel());
    match connection {
        Connection::Http(http) => {
            let mut discovery = http.request(Service::Receive, None)?;
            let advertisement = receive_advertisement(&mut reader, &mut discovery, true)?;
            http_end(&mut discovery)?;
            let (updates, request, report, data) =
                prepare_push(&advertisement, boundaries, options, atomic, prepare)?;
            if updates.is_empty() {
                return Ok((report, data));
            }
            let mut response = http.request(Service::Receive, Some(&request))?;
            let report = receive_status(&mut reader, &mut response, &updates)?;
            http_end(&mut response)?;
            Ok((report, data))
        }
        Connection::Ssh(ssh) => ssh.session(Service::Receive, |stream| {
            let advertisement = receive_advertisement(&mut reader, stream, false)?;
            let (updates, request, report, data) =
                prepare_push(&advertisement, boundaries, options, atomic, prepare)?;
            stream.write_all(&request)?;
            if updates.is_empty() {
                return Ok((report, data));
            }
            let report = receive_status(&mut reader, stream, &updates)?;
            Ok((report, data))
        }),
        // Approval refuses push to git:// before any connection is opened.
        Connection::Daemon(_) => Err(Error::Protocol("the git:// transport is read-only")),
    }
}

#[derive(Default)]
pub(super) struct Acknowledgments {
    pub(super) unpacked: bool,
    pub(super) refs: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

type PreparedPush<T> = (Vec<ReceiveUpdate>, Vec<u8>, Acknowledgments, T);

fn prepare_push<T>(
    advertisement: &ReceiveAdvertisement,
    boundaries: &Boundaries,
    options: &[Vec<u8>],
    atomic: bool,
    prepare: impl FnOnce(&ReceiveAdvertisement) -> Result<(Vec<ReceiveUpdate>, Vec<u8>, T), Error>,
) -> Result<PreparedPush<T>, Error> {
    if !options.is_empty() && !advertisement.push_options {
        return Err(Error::Protocol("remote does not support push options"));
    }
    if atomic && !advertisement.atomic {
        return Err(Error::Protocol(
            "the receiving end does not support --atomic push",
        ));
    }
    let (updates, pack, data) = prepare(advertisement)?;
    let mut request = Vec::new();
    if !pack.is_empty() {
        for id in boundaries {
            let hex = id.to_hex().map_err(crate::Error::from)?;
            pktline::append(&mut request, &[b"shallow ", hex.as_slice(), b"\n"].concat())?;
        }
    }
    for (index, update) in updates.iter().enumerate() {
        let old = update.old.to_hex().map_err(crate::Error::from)?;
        let new = update.new.to_hex().map_err(crate::Error::from)?;
        let mut line = [&old[..], b" ", &new, b" ", &update.name].concat();
        if index == 0 {
            line.extend_from_slice(b"\0report-status");
            if advertisement.agent {
                line.extend_from_slice(b" agent=");
                line.extend_from_slice(AGENT);
            }
            if !options.is_empty() {
                line.extend_from_slice(b" push-options");
            }
            if atomic {
                line.extend_from_slice(b" atomic");
            }
            if advertisement.ofs_delta {
                line.extend_from_slice(b" ofs-delta");
            }
            if advertisement.hash_advertised {
                line.extend_from_slice(b" object-format=");
                line.extend_from_slice(format_name(advertisement.hash));
            }
        }
        line.push(b'\n');
        pktline::append(&mut request, &line)?;
    }
    request.extend_from_slice(b"0000");
    if !updates.is_empty() && !options.is_empty() {
        for value in options {
            pktline::append(&mut request, value)?;
        }
        request.extend_from_slice(b"0000");
    }
    request.extend_from_slice(&pack);
    Ok((updates, request, Acknowledgments::default(), data))
}

fn receive_status(
    reader: &mut Reader<'_>,
    input: &mut (impl Read + ?Sized),
    updates: &[ReceiveUpdate],
) -> Result<Acknowledgments, Error> {
    let lines = reader.lines(input)?;
    let unpack = lines
        .first()
        .and_then(|line| line.strip_prefix(b"unpack "))
        .ok_or(Error::Protocol("missing remote unpack status"))?;
    let mut report = Acknowledgments {
        unpacked: unpack == b"ok",
        refs: BTreeMap::new(),
    };
    let expected: BTreeSet<_> = updates
        .iter()
        .map(|update| update.name.as_slice())
        .collect();
    for line in lines.into_iter().skip(1) {
        let (name, reason) = if let Some(name) = line.strip_prefix(b"ok ") {
            (name, None)
        } else if let Some(rest) = line.strip_prefix(b"ng ") {
            let at = rest
                .iter()
                .position(|&byte| byte == b' ')
                .ok_or(Error::Protocol("malformed rejected ref status"))?;
            (&rest[..at], Some(rest[at + 1..].to_vec()))
        } else {
            return Err(Error::Protocol("unrecognized receive-pack status"));
        };
        if !expected.contains(name) || report.refs.insert(name.to_vec(), reason).is_some() {
            return Err(Error::Protocol(
                "unexpected or duplicate remote ref acknowledgment",
            ));
        }
    }
    // A flush terminates the whole report. Never apply a prefix of a
    // malformed response to local tracking refs or upstream configuration.
    if report.refs.len() != expected.len() {
        return Err(Error::Protocol("incomplete remote ref acknowledgments"));
    }
    Ok(report)
}

enum Advertisement {
    V2(Capabilities),
    V0(Legacy),
}

/// A parsed v0/v1 upload-pack advertisement.
struct Legacy {
    refs: RemoteRefs,
    detailed: bool,
    side_band_64k: bool,
    ofs_delta: bool,
    include_tag: bool,
    no_progress: bool,
    agent: bool,
    object_format: bool,
}

fn legacy_advertisement(lines: &[Vec<u8>]) -> Result<Legacy, Error> {
    let lines = match lines.first().map(Vec::as_slice) {
        Some(b"version 1") => &lines[1..],
        _ => lines,
    };
    let mut legacy = Legacy {
        refs: RemoteRefs {
            object_format: HashKind::Sha1,
            refs: Vec::new(),
        },
        detailed: false,
        side_band_64k: false,
        ofs_delta: false,
        include_tag: false,
        no_progress: false,
        agent: false,
        object_format: false,
    };
    // Older upload-pack implementations and rgit advertise an empty
    // SHA-1 repository with only a flush. Reader::lines still requires
    // that packet, so a truncated advertisement cannot take this path.
    let Some((first, rest)) = lines.split_first() else {
        return Ok(legacy);
    };
    let nul = first
        .iter()
        .position(|&byte| byte == 0)
        .ok_or(Error::Protocol("Git ref advertisement lacks capabilities"))?;
    let mut symrefs = BTreeMap::new();
    let mut keys = BTreeSet::new();
    for word in first[nul + 1..].split(|&byte| byte == b' ') {
        if word.is_empty() {
            continue;
        }
        let mut parts = word.splitn(2, |&byte| byte == b'=');
        let key = parts.next().unwrap_or_default();
        let value = parts.next();
        if key.is_empty()
            || !key.iter().copied().all(capability_key_byte)
            || word.iter().any(u8::is_ascii_control)
        {
            return Err(Error::Protocol("invalid Git capability name"));
        }
        if key != b"symref" && !keys.insert(key) {
            return Err(Error::Protocol("duplicate Git capability"));
        }
        match (key, value) {
            (b"multi_ack_detailed", None) => legacy.detailed = true,
            (b"side-band-64k", None) => legacy.side_band_64k = true,
            (b"ofs-delta", None) => legacy.ofs_delta = true,
            (b"include-tag", None) => legacy.include_tag = true,
            (b"no-progress", None) => legacy.no_progress = true,
            (b"agent", Some(_)) => legacy.agent = true,
            (b"object-format", Some(name)) => {
                legacy.refs.object_format = hash_kind(name)?;
                legacy.object_format = true;
            }
            (b"symref", Some(mapping)) => {
                let colon = mapping
                    .iter()
                    .position(|&byte| byte == b':')
                    .ok_or(Error::Protocol("invalid symref capability"))?;
                let (name, target) = (&mapping[..colon], &mapping[colon + 1..]);
                ref_name(name)?;
                ref_name(target)?;
                if symrefs.insert(name.to_vec(), target.to_vec()).is_some() {
                    return Err(Error::Protocol("duplicate symref target"));
                }
            }
            (b"object-format" | b"symref", None) => {
                return Err(Error::Protocol("missing Git capability value"));
            }
            _ => {} // Unrequested optional capabilities do not affect the grammar.
        }
    }
    let hash = legacy.refs.object_format;
    let mut refs: Vec<RemoteRef> = Vec::new();
    let mut names = BTreeSet::new();
    for (index, line) in std::iter::once(&first[..nul])
        .chain(rest.iter().map(Vec::as_slice))
        .enumerate()
    {
        if line.starts_with(b"shallow ") {
            return Err(Error::Protocol("shallow remote requires Git protocol v2"));
        }
        let space = line
            .iter()
            .position(|&byte| byte == b' ')
            .ok_or(Error::Protocol("invalid Git ref advertisement"))?;
        let oid = id(hash, &line[..space])?;
        let name = &line[space + 1..];
        if index == 0 && name == b"capabilities^{}" {
            if !rest.is_empty() || oid.as_bytes().iter().any(|&byte| byte != 0) {
                return Err(Error::Protocol("invalid empty Git ref advertisement"));
            }
            if let Some(target) = symrefs.remove(b"HEAD".as_slice()) {
                refs.push(RemoteRef {
                    name: b"HEAD".to_vec(),
                    id: None,
                    symref_target: Some(target),
                    peeled: None,
                });
            }
            break;
        }
        if oid.as_bytes().iter().all(|&b| b == 0) {
            return Err(Error::Protocol("null advertised object ID"));
        }
        if let Some(base) = name.strip_suffix(b"^{}") {
            let previous = refs
                .last_mut()
                .filter(|reference| reference.name == base && reference.peeled.is_none())
                .ok_or(Error::Protocol("unexpected peeled Git ref"))?;
            previous.peeled = Some(oid.into());
            continue;
        }
        ref_name(name)?;
        if !names.insert(name.to_vec()) {
            return Err(Error::Protocol("duplicate advertised reference"));
        }
        refs.push(RemoteRef {
            name: name.to_vec(),
            id: Some(oid.into()),
            symref_target: symrefs.get(name).cloned(),
            peeled: None,
        });
    }
    refs.sort_by(|left, right| {
        (left.name != b"HEAD")
            .cmp(&(right.name != b"HEAD"))
            .then_with(|| left.name.cmp(&right.name))
    });
    legacy.refs.refs = refs;
    Ok(legacy)
}

/// One bounded negotiation round. Do not request thin-pack: quarantine
/// must be able to resolve every delta from the received pack alone.
const MAX_LEGACY_HAVES: usize = 32;

fn legacy_fetch_request(
    legacy: &Legacy,
    plan: &FetchRequest<'_>,
    include_tag: bool,
    options: &[Vec<u8>],
) -> Result<Vec<u8>, Error> {
    if legacy.refs.object_format != plan.hash {
        return Err(Error::Protocol(
            "server changed fetch capability or object format",
        ));
    }
    if legacy
        .refs
        .refs
        .iter()
        .all(|reference| reference.id.is_none())
    {
        return Err(Error::Protocol("server no longer advertises any objects"));
    }
    if plan.filter.is_some() {
        // A promisor read may retry FilterUnsupported with an unfiltered
        // v2 request. Never downgrade such a read to legacy wants.
        return Err(Error::Protocol("filtered fetch requires Git protocol v2"));
    }
    if plan.depth != Depth::Keep || !plan.previous.is_empty() {
        return Err(Error::Protocol("shallow fetch requires Git protocol v2"));
    }
    if !options.is_empty() {
        return Err(Error::Protocol("remote does not support server options"));
    }
    let mut request = Vec::new();
    for (index, oid) in plan.wants.iter().enumerate() {
        let hex = oid.to_hex().map_err(crate::Error::from)?;
        let mut line = [b"want ", hex.as_slice()].concat();
        if index == 0 {
            if legacy.side_band_64k {
                line.extend_from_slice(b" side-band-64k");
            }
            if legacy.detailed && !plan.haves.is_empty() {
                line.extend_from_slice(b" multi_ack_detailed");
            }
            if legacy.ofs_delta {
                line.extend_from_slice(b" ofs-delta");
            }
            if legacy.no_progress {
                line.extend_from_slice(b" no-progress");
            }
            if include_tag && legacy.include_tag {
                line.extend_from_slice(b" include-tag");
            }
            if legacy.agent {
                line.extend_from_slice(&[b" agent=", AGENT].concat());
            }
            if legacy.object_format {
                line.extend_from_slice(&[b" object-format=", format_name(plan.hash)].concat());
            }
        }
        line.push(b'\n');
        pktline::append(&mut request, &line)?;
    }
    if request.is_empty() {
        return Err(Error::Protocol("fetch has no wanted objects"));
    }
    request.extend_from_slice(b"0000");
    for oid in plan.haves.iter().take(MAX_LEGACY_HAVES) {
        let hex = oid.to_hex().map_err(crate::Error::from)?;
        pktline::append(&mut request, &[b"have ", hex.as_slice(), b"\n"].concat())?;
    }
    pktline::append(&mut request, b"done\n")?;
    Ok(request)
}

fn legacy_fetch_response(
    reader: &mut Reader<'_>,
    input: &mut (impl Read + ?Sized),
    out: &mut (impl Write + ?Sized),
    legacy: &Legacy,
    plan: &FetchRequest<'_>,
) -> Result<(), Error> {
    let offered: BTreeSet<_> = plan.haves.iter().take(MAX_LEGACY_HAVES).copied().collect();
    let mut acknowledgments = 0;
    loop {
        let Packet::Data(line) = reader.packet(input)? else {
            return Err(Error::Protocol("expected Git ACK or NAK before pack"));
        };
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if line == b"NAK" {
            break;
        }
        let mut fields = line
            .strip_prefix(b"ACK ")
            .ok_or(Error::Protocol("invalid Git acknowledgment"))?
            .splitn(2, |&b| b == b' ');
        let oid = id(plan.hash, fields.next().unwrap_or_default())?;
        if !offered.contains(&oid) {
            return Err(Error::Protocol("server acknowledged an unoffered object"));
        }
        match fields.next() {
            None => break,
            Some(b"common" | b"ready") if legacy.detailed && acknowledgments <= offered.len() => {
                acknowledgments += 1
            }
            _ => return Err(Error::Protocol("invalid Git acknowledgment status")),
        }
    }
    if legacy.side_band_64k {
        return sideband_pack(reader, input, out);
    }
    // A raw v0 pack runs to EOF. Keep the same streaming and cancellation
    // limits as sideband reception and leave trailer verification to quarantine.
    let mut total = 0;
    loop {
        reader.cancel.check()?;
        let count = input.read(&mut reader.buffer)?;
        if count == 0 {
            return if total == 0 {
                Err(Error::Protocol("missing Git pack"))
            } else {
                Ok(())
            };
        }
        total += count as u64;
        if total > MAX_STREAM_PACK {
            return Err(Error::Protocol("fetched pack exceeds size limit"));
        }
        out.write_all(&reader.buffer[..count])?;
    }
}

#[cfg(test)]
mod dst_sessions;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::ShallowCut;

    fn advertisement(lines: &[&[u8]]) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        pktline::append(&mut bytes, b"version 2\n")?;
        for line in lines {
            pktline::append(&mut bytes, line)?;
        }
        bytes.extend_from_slice(b"0000");
        Ok(bytes)
    }

    #[test]
    fn orca_negotiation_rejects_unoffered_or_duplicate_ack() -> Result<(), Error> {
        let cancel = Cancellation::default();
        let tip = Oid::Sha1([1; 20]);
        let offered = BTreeSet::from([tip]);
        let ack = format!("ACK {}\n", crate::ObjectId::from(tip));
        for (rows, expected) in [
            (vec!["NAK\n"], Some(false)),
            (vec![ack.as_str(), "ready\n"], Some(true)),
            (vec![ack.as_str(), ack.as_str()], None),
            (vec!["ACK 2222222222222222222222222222222222222222\n"], None),
        ] {
            let mut data = Vec::new();
            pktline::append(&mut data, b"acknowledgments\n")?;
            for row in rows {
                pktline::append(&mut data, row.as_bytes())?;
            }
            data.extend_from_slice(b"0000");
            let mut reader = Reader::new(&cancel);
            assert_eq!(
                acknowledgments(&mut reader, &mut data.as_slice(), HashKind::Sha1, &offered).ok(),
                expected
            );
        }
        Ok(())
    }

    // upstream=t5703
    #[test]
    fn wanted_refs_must_match_the_discovery_snapshot() -> Result<(), Error> {
        let cancel = Cancellation::default();
        let cap = v2_capabilities(
            &[b"version 2".to_vec(), b"fetch=ref-in-want".to_vec()],
            &PromisorPolicy::None,
        )?;
        let hex = "1".repeat(40);
        let oid = id(cap.hash, hex.as_bytes())?;
        let reference = RemoteRef {
            name: b"refs/heads/main".to_vec(),
            id: Some(oid.into()),
            symref_target: None,
            peeled: None,
        };
        let plan = FetchRequest {
            named: &[&reference],
            hash: cap.hash,
            previous: &BTreeSet::new(),
            wants: &BTreeSet::from([oid]),
            depth: Depth::Keep,
            filter: None,
            haves: &BTreeSet::new(),
        };
        let row = format!("{hex} refs/heads/main\n");
        for (rows, valid) in [
            (vec![row.clone()], true),
            (vec![], false),
            (vec![row.replace("main", "other")], false),
            (vec![row.replace('1', "2")], false),
            (vec![row.clone(), row], false),
        ] {
            let mut bytes = Vec::new();
            pktline::append(&mut bytes, b"wanted-refs\n")?;
            for record in rows {
                pktline::append(&mut bytes, record.as_bytes())?;
            }
            bytes.extend_from_slice(b"0001");
            pktline::append(&mut bytes, b"packfile\n")?;
            pktline::append(&mut bytes, b"\x01PACK")?;
            bytes.extend_from_slice(b"0000");
            let mut out = Vec::new();
            let result = fetch_response(
                &mut Reader::new(&cancel),
                &mut bytes.as_slice(),
                &mut out,
                &cap,
                &plan,
            );
            assert_eq!(result.is_ok(), valid);
            assert_eq!(out.is_empty(), !valid);
        }
        Ok(())
    }

    #[test]
    fn fetch_capabilities_compose_with_hash_options_filter_and_shallow_cut() -> Result<(), Error> {
        let cancel = Cancellation::default();
        let mut reader = Reader::new(&cancel);
        let policy = &PromisorPolicy::None;
        let caps = advertisement(&[
            b"agent=git/fixture\n",
            b"ls-refs\n",
            b"fetch=shallow filter wait-for-done\n",
            b"object-format=sha256\n",
            b"server-option\n",
        ])?;
        let Advertisement::V2(cap) =
            upload_advertisement(policy, &mut reader, &mut caps.as_slice(), false)?
        else {
            return Err(Error::Protocol("expected v2"));
        };
        let empty = BTreeSet::new();
        let plan = FetchRequest {
            named: &[],
            hash: HashKind::Sha256,
            previous: &empty,
            wants: &empty,
            depth: Depth::Cut(ShallowCut {
                since: Some(42),
                exclude: &[b"refs/tags/old"],
            }),
            filter: Some(&super::super::promisor::Filter::BlobNone),
            haves: &empty,
        };
        let mut options = vec![b"mode=one".to_vec(), b"mode=two".to_vec()];
        let request = fetch_request(&cap, &plan, false, &options, true)?;
        let assert_order = |wire: &[u8], ordered: &[&[u8]]| {
            let mut tail = wire;
            for entry in ordered {
                let offset = tail
                    .windows(entry.len())
                    .position(|window| window == *entry);
                assert!(
                    offset.is_some(),
                    "missing request field {entry:?} in {:?}",
                    tail.escape_ascii()
                );
                tail = &tail[offset.unwrap_or_default() + entry.len()..];
            }
        };
        assert_order(
            &request,
            &[
                b"object-format=sha256\n",
                b"agent=rgit/",
                b"server-option=mode=one\n",
                b"server-option=mode=two\n",
                b"0001",
                b"wait-for-done\n",
                b"deepen-since 42\n",
                b"deepen-not refs/tags/old\n",
                b"filter blob:none\n",
                b"done\n",
                b"0000",
            ],
        );
        let wrong = FetchRequest {
            hash: HashKind::Sha1,
            ..plan
        };
        assert!(fetch_request(&cap, &wrong, false, &options, true).is_err());

        let bare = advertisement(&[b"ls-refs\n", b"fetch\n"])?;
        let Advertisement::V2(cap) =
            upload_advertisement(policy, &mut reader, &mut bare.as_slice(), false)?
        else {
            return Err(Error::Protocol("expected v2"));
        };
        assert!(ls_request(&cap, false, &options).is_err());
        options.clear();
        let request = ls_request(&cap, false, &options)?;
        assert!(!request.windows(6).any(|window| window == b"agent="));

        let malformed = advertisement(&[b"bad key\n"])?;
        assert!(
            upload_advertisement(policy, &mut reader, &mut malformed.as_slice(), false).is_err()
        );
        Ok(())
    }

    #[test]
    fn wire_control_limits_fail_closed_at_limit_plus_one() -> Result<(), Error> {
        assert_eq!(MAX_REFS, 1_000_000);
        assert_eq!(MAX_CONTROL_BYTES, 128 * 1024 * 1024);

        /// Zero-copy streaming pkt-line source generating `count` copies of `packet`
        /// followed by a `0000` flush packet so we can test 1M+ lines / >128 MiB
        /// without pre-allocating huge input buffers.
        struct RepeatingPkt {
            packet: Vec<u8>,
            remaining: usize,
            pos: usize,
            flushed: bool,
        }
        impl Read for RepeatingPkt {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let mut written = 0;
                while written < out.len() {
                    if self.remaining == 0 {
                        if self.flushed {
                            break;
                        }
                        let flush = b"0000";
                        let n = (flush.len() - self.pos).min(out.len() - written);
                        out[written..written + n].copy_from_slice(&flush[self.pos..self.pos + n]);
                        self.pos += n;
                        written += n;
                        if self.pos == flush.len() {
                            self.flushed = true;
                            self.pos = 0;
                        }
                        continue;
                    }
                    let n = (self.packet.len() - self.pos).min(out.len() - written);
                    out[written..written + n].copy_from_slice(&self.packet[self.pos..self.pos + n]);
                    self.pos += n;
                    written += n;
                    if self.pos == self.packet.len() {
                        self.pos = 0;
                        self.remaining -= 1;
                    }
                }
                Ok(written)
            }
        }

        let cancel = Cancellation::default();
        let mut tiny_pkt = Vec::new();
        pktline::append(&mut tiny_pkt, b"a\n")?;

        // 1. Exactly MAX_REFS (1,000,000) control lines succeed.
        let mut reader = Reader::new(&cancel);
        let mut at_limit = RepeatingPkt {
            packet: tiny_pkt.clone(),
            remaining: MAX_REFS,
            pos: 0,
            flushed: false,
        };
        let lines = reader.lines(&mut at_limit)?;
        assert_eq!(lines.len(), MAX_REFS);
        drop(lines);

        // 2. MAX_REFS + 1 (1,000,001) control lines fail closed.
        let mut reader = Reader::new(&cancel);
        let mut over_refs = RepeatingPkt {
            packet: tiny_pkt,
            remaining: MAX_REFS + 1,
            pos: 0,
            flushed: false,
        };
        assert!(matches!(
            reader.lines(&mut over_refs),
            Err(Error::Protocol("Git control response exceeds limits"))
        ));

        // 3. Control bytes exceeding MAX_CONTROL_BYTES (128 MiB + 1) fail closed.
        let mut big_pkt = Vec::new();
        let chunk_payload = vec![b'x'; 60 * 1024];
        pktline::append(&mut big_pkt, &chunk_payload)?;
        let count_over_bytes = (MAX_CONTROL_BYTES / chunk_payload.len()) + 1;
        let mut reader = Reader::new(&cancel);
        let mut over_bytes = RepeatingPkt {
            packet: big_pkt,
            remaining: count_over_bytes,
            pos: 0,
            flushed: false,
        };
        assert!(matches!(
            reader.lines(&mut over_bytes),
            Err(Error::Protocol("Git control response exceeds limits"))
        ));
        Ok(())
    }

    #[test]
    fn scaling_wire_ref_advertisement_and_ls_refs_linear_across_n_2n_4n() -> Result<(), Error> {
        struct CountingChunkReader<'a> {
            data: &'a [u8],
            pos: usize,
            chunk: usize,
            bytes_transferred: usize,
        }
        impl Read for CountingChunkReader<'_> {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let n = out.len().min(self.chunk).min(self.data.len() - self.pos);
                out[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                self.bytes_transferred += n;
                Ok(n)
            }
        }

        let cancel = Cancellation::default();
        let cap = v2_capabilities(
            &[b"version 2".to_vec(), b"ls-refs".to_vec()],
            &PromisorPolicy::None,
        )?;
        let oid = "1".repeat(40);
        let mut ls_headers = Vec::new();
        let mut legacy_headers = Vec::new();
        let mut ls_transferred = Vec::new();

        for n in [2_000usize, 4_000, 8_000] {
            // 1. Protocol v2 `ls-refs` response under fragmented 13-byte chunk reads.
            let mut ls_wire = Vec::new();
            for i in 0..n {
                let line = format!("{oid} refs/tags/v{i:06}\n");
                pktline::append(&mut ls_wire, line.as_bytes())?;
            }
            ls_wire.extend_from_slice(b"0000");

            HEADER_BYTES.set(0);
            let mut reader = Reader::new(&cancel);
            let mut input = CountingChunkReader {
                data: &ls_wire,
                pos: 0,
                chunk: 13,
                bytes_transferred: 0,
            };
            let lines = reader.lines(&mut input)?;
            let parsed = parse_ls_refs(&cap, &lines)?;
            assert_eq!(parsed.refs.len(), n);
            assert_eq!(input.bytes_transferred, ls_wire.len());
            ls_headers.push(HEADER_BYTES.get());
            ls_transferred.push(input.bytes_transferred);

            // 2. Protocol v0/v1 legacy ref advertisement under fragmented 13-byte chunk reads.
            let mut legacy_wire = Vec::new();
            for i in 0..n {
                let line = if i == 0 {
                    format!("{oid} refs/tags/v{i:06}\0side-band-64k ofs-delta\n")
                } else {
                    format!("{oid} refs/tags/v{i:06}\n")
                };
                pktline::append(&mut legacy_wire, line.as_bytes())?;
            }
            legacy_wire.extend_from_slice(b"0000");

            HEADER_BYTES.set(0);
            let mut reader = Reader::new(&cancel);
            let mut input = CountingChunkReader {
                data: &legacy_wire,
                pos: 0,
                chunk: 13,
                bytes_transferred: 0,
            };
            let lines = reader.lines(&mut input)?;
            let legacy = legacy_advertisement(&lines)?;
            assert_eq!(legacy.refs.refs.len(), n);
            assert_eq!(input.bytes_transferred, legacy_wire.len());
            legacy_headers.push(HEADER_BYTES.get());
        }

        // Exact 4*(n+1) header bytes scanned across n / 2n / 4n (strictly O(n)).
        assert_eq!(ls_headers, [4 * 2_001, 4 * 4_001, 4 * 8_001]);
        assert_eq!(legacy_headers, [4 * 2_001, 4 * 4_001, 4 * 8_001]);
        assert!(
            ls_transferred[2] * 10 <= ls_transferred[0] * 41,
            "superlinear wire transfer bytes across n/2n/4n: {ls_transferred:?}"
        );
        Ok(())
    }
}

#[cfg(test)]
std::thread_local! {static HEADER_BYTES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};}

#[test]
fn scaling_fragmented_ingest() -> Result<(), Box<dyn std::error::Error>> {
    use crate::store::{loose::INFLATE_BYTES, pack};
    struct Single<'a>(&'a [u8]);
    impl Read for Single<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            let len = bytes.len().min(1);
            self.0.read(&mut bytes[..len])
        }
    }
    let work = |n: u8| -> Result<[usize; 2], Box<dyn std::error::Error>> {
        let mut bytes = Vec::new();
        for i in 0..n {
            pktline::append(&mut bytes, &[i; 32]).map_err(Error::from)?;
        }
        let cancel = Cancellation::default();
        let mut reader = Reader::new(&cancel);
        let mut input = Single(&bytes);
        HEADER_BYTES.set(0);
        for i in 0..n {
            assert!(matches!(reader.packet(&mut input)?, Packet::Data(data) if data==[i;32]));
        }
        assert!(reader.packet_or_eof(&mut input)?.is_none());
        assert_eq!(HEADER_BYTES.get(), 4 * usize::from(n));
        let raw = pack::chain_pack(n)?;
        INFLATE_BYTES.set(0);
        let live = pack::transfer::index_live_pack(
            Single(&raw),
            raw.len() as u64,
            true,
            HashKind::Sha1,
            || Ok(()),
            |_| Ok(None),
        )?;
        assert_eq!(live.objects.len(), usize::from(n));
        let compressed = raw.len() - 12 - 20 - usize::from(n) - 20 * (usize::from(n) - 2);
        assert_eq!(INFLATE_BYTES.get(), compressed);
        Ok([HEADER_BYTES.get(), INFLATE_BYTES.get()])
    };
    let small = work(10)?;
    let large = work(100)?;
    for i in 0..2 {
        crate::tenfold_budget(
            ["packet header bytes", "zlib bytes"][i],
            small[i],
            large[i],
            12,
        );
    }
    Ok(())
}
