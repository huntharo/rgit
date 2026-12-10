use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
};

use rgit_kernel::{
    oid::{HashKind, Oid},
    pktline::{self, Header},
    refname::validate_refname,
};

use super::{
    Cancellation, Error, RemoteRef, RemoteRefs, SshService as Service,
    client::Connection,
    local::FetchRequest,
    shallow::{Boundaries, Depth},
};

pub(super) const MAX_REFS: usize = 65_536;
const MAX_CONTROL_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_PACK: usize = 512 * 1024 * 1024;

enum Packet<'a> {
    Flush,
    Delimiter,
    End,
    Data(&'a [u8]),
}

struct Reader<'a> {
    buffer: Vec<u8>,
    cancel: &'a Cancellation,
}

impl<'a> Reader<'a> {
    fn new(cancel: &'a Cancellation) -> Self {
        Self {
            buffer: vec![0; pktline::MAX_PACKET - 4],
            cancel,
        }
    }

    fn packet(&mut self, input: &mut (impl Read + ?Sized)) -> Result<Packet<'_>, Error> {
        self.cancel.check()?;
        let mut prefix = [0; 4];
        input.read_exact(&mut prefix)?;
        Ok(match pktline::header(prefix)? {
            Header::Flush => Packet::Flush,
            Header::Delimiter => Packet::Delimiter,
            Header::ResponseEnd => Packet::End,
            Header::Data(length) => {
                let data = &mut self.buffer[..length];
                input.read_exact(data)?;
                if data.starts_with(b"ERR ") {
                    return Err(Error::Protocol("server reported a Git protocol error"));
                }
                Packet::Data(data)
            }
        })
    }

    fn lines(&mut self, input: &mut (impl Read + ?Sized)) -> Result<Vec<Vec<u8>>, Error> {
        let mut lines = Vec::new();
        let mut size = 0;
        loop {
            match self.packet(input)? {
                Packet::Data(data) => {
                    size += data.len();
                    if size > MAX_CONTROL_BYTES || lines.len() >= MAX_REFS {
                        return Err(Error::Protocol("Git control response exceeds limits"));
                    }
                    lines.push(data.strip_suffix(b"\n").unwrap_or(data).to_vec());
                }
                Packet::Flush => return Ok(lines),
                _ => return Err(Error::Protocol("unexpected Git control packet")),
            }
        }
    }
}

fn format_name(hash: HashKind) -> &'static [u8] {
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

fn ref_name(name: &[u8]) -> Result<(), Error> {
    if name == b"HEAD" || (name.starts_with(b"refs/") && validate_refname(name).is_ok()) {
        Ok(())
    } else {
        Err(Error::Protocol("invalid advertised reference name"))
    }
}

struct Capabilities {
    hash: HashKind,
    advertise_hash: bool,
    ls_refs: bool,
    unborn: bool,
    fetch: bool,
    shallow: bool,
    filter: bool,
    bundle_uri: bool,
}

fn capabilities(
    read: &mut Reader<'_>,
    input: &mut (impl Read + ?Sized),
    http: bool,
) -> Result<Capabilities, Error> {
    let mut lines = read.lines(input)?;
    if http && lines.as_slice() == [b"# service=git-upload-pack".to_vec()] {
        lines = read.lines(input)?;
    }
    if lines.first().map(Vec::as_slice) != Some(b"version 2") {
        return Err(Error::Protocol("server did not offer Git protocol v2"));
    }
    let mut result = Capabilities {
        hash: HashKind::Sha1,
        advertise_hash: false,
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
                result.shallow = value.split(|&b| b == b' ').any(|item| item == b"shallow");
                result.filter = value.split(|&b| b == b' ').any(|item| item == b"filter");
            }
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

fn command(cap: &Capabilities, name: &[u8]) -> Result<Vec<u8>, Error> {
    let mut request = Vec::new();
    pktline::append(&mut request, &[b"command=", name, b"\n"].concat())?;
    if cap.advertise_hash {
        pktline::append(
            &mut request,
            &[b"object-format=", format_name(cap.hash), b"\n"].concat(),
        )?;
    }
    request.extend_from_slice(b"0001");
    Ok(request)
}

fn ls_request(cap: &Capabilities, filter: bool) -> Result<Vec<u8>, Error> {
    if filter && (!cap.fetch || !cap.filter) {
        return Err(Error::FilterUnsupported);
    }
    if !cap.ls_refs {
        return Err(Error::Protocol("server omitted ls-refs capability"));
    }
    let mut request = command(cap, b"ls-refs")?;
    pktline::append(&mut request, b"peel\n")?;
    pktline::append(&mut request, b"symrefs\n")?;
    if cap.unborn {
        pktline::append(&mut request, b"unborn\n")?;
    }
    request.extend_from_slice(b"0000");
    Ok(request)
}

pub(super) fn ls_refs(conn: &mut Connection<'_>, filter: bool) -> Result<RemoteRefs, Error> {
    let mut reader = Reader::new(conn.cancel());
    let (cap, lines) = match conn {
        Connection::Http(http) => {
            let cap = capabilities(&mut reader, &mut http.request(Service::Upload, None)?, true)?;
            let request = ls_request(&cap, filter)?;
            let mut response = http.request(Service::Upload, Some(&request))?;
            let lines = reader.lines(&mut response)?;
            http_end(&mut response)?;
            (cap, lines)
        }
        Connection::Ssh(ssh) => ssh.session(Service::Upload, |stream| {
            let cap = capabilities(&mut reader, stream, false)?;
            stream.write_all(&ls_request(&cap, filter)?)?;
            let lines = reader.lines(stream)?;
            stream.write_all(b"0000")?;
            Ok((cap, lines))
        })?,
    };
    let mut refs = BTreeMap::new();
    for line in &lines {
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

pub(super) fn bundle_uris(conn: &mut Connection<'_>) -> Result<Vec<Vec<u8>>, Error> {
    let mut reader = Reader::new(conn.cancel());
    let request = |cap: &Capabilities| -> Result<Option<Vec<u8>>, Error> {
        if !cap.bundle_uri {
            return Ok(None);
        }
        let mut bytes = command(cap, b"bundle-uri")?;
        bytes.extend_from_slice(b"0000");
        Ok(Some(bytes))
    };
    match conn {
        Connection::Http(http) => {
            let cap = capabilities(&mut reader, &mut http.request(Service::Upload, None)?, true)?;
            let Some(request) = request(&cap)? else {
                return Ok(Vec::new());
            };
            let mut response = http.request(Service::Upload, Some(&request))?;
            let lines = reader.lines(&mut response)?;
            http_end(&mut response)?;
            Ok(lines)
        }
        Connection::Ssh(ssh) => ssh.session(Service::Upload, |stream| {
            let cap = capabilities(&mut reader, stream, false)?;
            let Some(request) = request(&cap)? else {
                stream.write_all(b"0000")?;
                return Ok(Vec::new());
            };
            stream.write_all(&request)?;
            let lines = reader.lines(stream)?;
            stream.write_all(b"0000")?;
            Ok(lines)
        }),
    }
}

fn fetch_request(
    cap: &Capabilities,
    plan: &FetchRequest<'_>,
    include_tag: bool,
) -> Result<Vec<u8>, Error> {
    let FetchRequest {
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
    let mut request = command(cap, b"fetch")?;
    // Never request a thin pack. Only verified bundle tips are used as haves.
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
    let limit = match depth {
        Depth::Keep => None,
        Depth::Limit(limit) => Some(limit.get()),
        Depth::Complete => Some(i32::MAX as u32),
    };
    if let Some(limit) = limit {
        pktline::append(&mut request, format!("deepen {limit}\n").as_bytes())?;
    }
    if let Some(filter) = filter {
        if !cap.filter {
            return Err(Error::FilterUnsupported);
        }
        pktline::append(&mut request, format!("filter {filter}\n").as_bytes())?;
    }
    for oid in haves {
        let hex = oid.to_hex().map_err(crate::Error::from)?;
        pktline::append(&mut request, &[b"have ", hex.as_slice(), b"\n"].concat())?;
    }
    for oid in wants {
        let hex = oid.to_hex().map_err(crate::Error::from)?;
        pktline::append(&mut request, &[b"want ", hex.as_slice(), b"\n"].concat())?;
    }
    pktline::append(&mut request, b"done\n")?;
    request.extend_from_slice(b"0000");
    Ok(request)
}

pub(super) fn fetch(
    conn: &mut Connection<'_>,
    plan: &FetchRequest<'_>,
    include_tag: bool,
    out: &mut impl Write,
) -> Result<Boundaries, Error> {
    let mut reader = Reader::new(conn.cancel());
    match conn {
        Connection::Http(http) => {
            let cap = capabilities(&mut reader, &mut http.request(Service::Upload, None)?, true)?;
            let request = fetch_request(&cap, plan, include_tag)?;
            let mut response = http.request(Service::Upload, Some(&request))?;
            let next = fetch_response(&mut reader, &mut response, out, &cap, plan.previous)?;
            http_end(&mut response)?;
            Ok(next)
        }
        Connection::Ssh(ssh) => ssh.session(Service::Upload, |stream| {
            let cap = capabilities(&mut reader, stream, false)?;
            stream.write_all(&fetch_request(&cap, plan, include_tag)?)?;
            let next = fetch_response(&mut reader, stream, out, &cap, plan.previous)?;
            stream.write_all(b"0000")?;
            Ok(next)
        }),
    }
}

fn fetch_response(
    reader: &mut Reader<'_>,
    input: &mut (impl Read + ?Sized),
    out: &mut impl Write,
    cap: &Capabilities,
    previous: &Boundaries,
) -> Result<Boundaries, Error> {
    let mut next = previous.clone();
    let mut section = reader.packet(input)?;
    if matches!(section, Packet::Data(b"shallow-info\n" | b"shallow-info")) && cap.shallow {
        let mut seen = BTreeSet::new();
        loop {
            let data = match reader.packet(input)? {
                Packet::Delimiter => break,
                Packet::Data(data) => data.strip_suffix(b"\n").unwrap_or(data),
                _ => return Err(Error::Protocol("incomplete shallow-info section")),
            };
            let (hex, add) = if let Some(hex) = data.strip_prefix(b"shallow ") {
                (hex, true)
            } else if let Some(hex) = data.strip_prefix(b"unshallow ") {
                (hex, false)
            } else {
                return Err(Error::Protocol("invalid shallow-info record"));
            };
            let oid = id(cap.hash, hex)?;
            if !seen.insert(oid) || seen.len() > MAX_REFS || (!add && !next.remove(&oid)) {
                return Err(Error::Protocol("invalid or excessive shallow-info records"));
            }
            if add {
                next.insert(oid);
            }
        }
        section = reader.packet(input)?;
    }
    if !matches!(section, Packet::Data(b"packfile\n" | b"packfile")) {
        return Err(Error::Protocol("expected Git v2 packfile section"));
    }
    let mut total = 0;
    let mut wire_bytes = 0;
    loop {
        match reader.packet(input)? {
            Packet::Data(data) => {
                wire_bytes += data.len() + 4;
                if wire_bytes > MAX_PACK + MAX_CONTROL_BYTES {
                    return Err(Error::Protocol("fetch response exceeds size limit"));
                }
                match data {
                    [1, bytes @ ..] => {
                        total += bytes.len();
                        if total > MAX_PACK {
                            return Err(Error::Protocol("fetched pack exceeds size limit"));
                        }
                        out.write_all(bytes)?;
                    }
                    [2, ..] => {}
                    [3, ..] => return Err(Error::Protocol("remote failed to produce pack")),
                    _ => return Err(Error::Protocol("invalid pack sideband")),
                }
            }
            Packet::Flush if total != 0 => return Ok(next),
            _ => return Err(Error::Protocol("incomplete Git pack response")),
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
    })
}

pub(super) fn push<T>(
    connection: &mut Connection<'_>,
    boundaries: &Boundaries,
    prepare: impl FnOnce(&ReceiveAdvertisement) -> Result<(Vec<ReceiveUpdate>, Vec<u8>, T), Error>,
) -> Result<(Acknowledgments, T), Error> {
    let mut reader = Reader::new(connection.cancel());
    match connection {
        Connection::Http(http) => {
            let mut discovery = http.request(Service::Receive, None)?;
            let advertisement = receive_advertisement(&mut reader, &mut discovery, true)?;
            http_end(&mut discovery)?;
            let (updates, request, report, data) =
                prepare_push(&advertisement, boundaries, prepare)?;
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
                prepare_push(&advertisement, boundaries, prepare)?;
            stream.write_all(&request)?;
            if updates.is_empty() {
                return Ok((report, data));
            }
            let report = receive_status(&mut reader, stream, &updates)?;
            Ok((report, data))
        }),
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
    prepare: impl FnOnce(&ReceiveAdvertisement) -> Result<(Vec<ReceiveUpdate>, Vec<u8>, T), Error>,
) -> Result<PreparedPush<T>, Error> {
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
    Ok(report)
}
