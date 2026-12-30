use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
    num::NonZeroU32,
};

use rgit_kernel::{
    oid::{HashKind, ObjectKind, Oid},
    transport::server_option_byte,
};

use super::{Error, HiddenRefs, effective_config, finish, line, packet_line_limit, sideband, wire};
use crate::{
    ObjectId, Repository,
    store::{self, odb::ReadSession},
    transport::{
        Cancellation, RemoteRefs, local,
        promisor::Filter,
        push,
        shallow::{Boundaries, Depth, ShallowCut},
    },
    write::failpoint,
};

/// Versions of the fetch protocol negotiated through the transport.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Protocol {
    #[default]
    V0,
    V1,
    V2,
}

impl Protocol {
    pub fn negotiate(extra: &[u8]) -> Self {
        let mut version = Self::V0;
        for parameter in extra.split(|&byte| byte == b':') {
            match parameter {
                b"version=2" => return Self::V2,
                b"version=1" => version = Self::V1,
                _ => {}
            }
        }
        version
    }
}

/// Whether the caller already performed service discovery on a separate request.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ServiceMode {
    #[default]
    Stateful,
    Stateless,
    Advertise,
}

impl HiddenRefs {
    fn load<'a>(entries: impl Iterator<Item = &'a crate::store::config::Entry>) -> Self {
        let rules = entries
            .filter(|entry| {
                matches!(entry.section.as_ref(), b"uploadpack" | b"transfer")
                    && entry.subsection.is_none()
                    && entry.name == b"hiderefs"
            })
            .filter_map(|entry| entry.value.clone())
            .collect();
        Self(rules)
    }

    fn filter(&self, mut refs: RemoteRefs) -> (RemoteRefs, BTreeSet<Oid>) {
        let mut hidden_tips = BTreeSet::new();
        if !self.0.is_empty() {
            refs.refs.retain(|reference| {
                if self.is_hidden(&reference.name) {
                    if let Some(id) = reference.id {
                        hidden_tips.insert(id.oid());
                    }
                    if let Some(peeled) = reference.peeled {
                        hidden_tips.insert(peeled.oid());
                    }
                    false
                } else {
                    true
                }
            });
        }
        // Keep `HEAD` first and every `refs/*` name strictly sorted so
        // binary search in `want-ref` is sound across every ref backend.
        refs.refs.sort_by(|left, right| left.name.cmp(&right.name));
        (refs, hidden_tips)
    }
}

/// Serve an upload-pack exchange. The caller owns authentication and the stream.
pub fn upload_pack(
    repo: &Repository,
    version: Protocol,
    mode: ServiceMode,
    input: &mut impl Read,
    output: &mut impl Write,
) -> Result<(), Error> {
    let cancel = Cancellation::default();
    let overrides = crate::config_overrides();
    if effective_config(repo, &overrides).any(|entry| {
        matches!(entry.section.as_ref(), b"uploadpack" | b"transfer")
            && entry.name == b"packobjectshook"
    }) {
        return Err(Error::Protocol("unsupported upload-pack pack hook"));
    }
    let hidden = HiddenRefs::load(effective_config(repo, &overrides));
    let filter = repo.config_bool("uploadpack.allowfilter")?.unwrap_or(false);
    let result = if version == Protocol::V2 {
        let features = Features {
            filter,
            ref_in_want: repo
                .config_bool("uploadpack.allowrefinwant")?
                .unwrap_or(false),
            promisors: wire::advertise_promisors(repo)?,
            bundles: super::super::bundle_uri::advertised(repo)?,
            object_info: repo
                .config_bool("transfer.advertiseobjectinfo")?
                .unwrap_or(false),
        };
        if mode != ServiceMode::Stateless {
            failpoint("transport.upload-before-advertise")?;
            line(output, b"version 2\n")?;
            line(output, &[b"agent=", wire::AGENT, b"\n"].concat())?;
            line(output, b"ls-refs=unborn\n")?;
            let mut fetch = b"fetch=shallow wait-for-done".to_vec();
            if filter {
                fetch.extend_from_slice(b" filter");
            }
            if features.ref_in_want {
                fetch.extend_from_slice(b" ref-in-want");
            }
            fetch.push(b'\n');
            line(output, &fetch)?;
            line(output, b"server-option\n")?;
            line(
                output,
                &[
                    b"object-format=",
                    wire::format_name(repo.object_hash()),
                    b"\n",
                ]
                .concat(),
            )?;
            if let Some(sid) = super::session_id(repo)? {
                line(output, format!("{sid}\n").as_bytes())?;
            }
            if features.object_info {
                line(output, b"object-info=size type\n")?;
            }
            if features.bundles.is_some() {
                line(output, b"bundle-uri\n")?;
            }
            if !features.promisors.names.is_empty() {
                line(
                    output,
                    &[
                        b"promisor-remote=".as_slice(),
                        &features.promisors.fields,
                        b"\n",
                    ]
                    .concat(),
                )?;
            }
            finish(output)?;
        }
        if mode == ServiceMode::Advertise {
            return Ok(());
        }
        serve_v2(repo, mode, &features, &hidden, input, output, &cancel)
    } else {
        let (refs, hidden_tips) = hidden.filter(local::list(repo, &cancel)?);
        if mode != ServiceMode::Stateless {
            failpoint("transport.upload-before-advertise")?;
            if version == Protocol::V1 {
                line(output, b"version 1\n")?;
            }
            advertise_legacy(&refs, filter, super::session_id(repo)?, output)?;
        }
        if mode == ServiceMode::Advertise {
            return Ok(());
        }
        serve_legacy(
            repo,
            mode,
            filter,
            &refs,
            &hidden_tips,
            input,
            output,
            &cancel,
        )
    };
    if matches!(
        result,
        Err(Error::InvalidFilter | Error::InvalidSparseFilter(_))
    ) {
        line(output, wire::FILTER_ERR)?;
        output.flush()?;
    }
    result
}

fn advertise_legacy(
    refs: &RemoteRefs,
    filter: bool,
    sid: Option<String>,
    output: &mut impl Write,
) -> Result<(), Error> {
    let hash = refs.object_format;
    let mut capabilities = b"multi_ack_detailed side-band side-band-64k thin-pack ofs-delta shallow deepen-since deepen-not deepen-relative include-tag no-progress".to_vec();
    if let Some(id) = sid {
        capabilities.push(b' ');
        capabilities.extend_from_slice(id.as_bytes());
    }
    if filter {
        capabilities.extend_from_slice(b" filter");
    }
    if let Some(target) = refs
        .refs
        .first()
        .filter(|r| r.name == b"HEAD")
        .and_then(|r| r.symref_target.as_deref())
    {
        capabilities.extend_from_slice(b" symref=HEAD:");
        capabilities.extend_from_slice(target);
    }
    capabilities.extend_from_slice(
        &[
            b" object-format=",
            wire::format_name(hash),
            b" agent=",
            wire::AGENT,
        ]
        .concat(),
    );
    let mut first = true;
    for reference in &refs.refs {
        super::super::fetch_pack::bump_upload_advertised_refs(1);
        if let Some(id) = reference.id {
            let mut record = [id.to_string().as_bytes(), b" ", &reference.name].concat();
            if first {
                record.push(0);
                record.extend_from_slice(&capabilities);
                first = false;
            }
            record.push(b'\n');
            line(output, &record)?;
            if let Some(peeled) = reference.peeled {
                line(
                    output,
                    &[
                        peeled.to_string().as_bytes(),
                        b" ",
                        &reference.name,
                        b"^{}\n",
                    ]
                    .concat(),
                )?;
            }
        }
    }
    if first && hash != HashKind::Sha1 {
        line(
            output,
            &[
                ObjectId::null(hash).to_string().as_bytes(),
                b" capabilities^{}\0",
                &capabilities,
                b"\n",
            ]
            .concat(),
        )?;
    }
    finish(output)
}

struct Features {
    bundles: Option<Vec<Vec<u8>>>,
    object_info: bool,
    filter: bool,
    ref_in_want: bool,
    promisors: wire::AdvertisedPromisors,
}

fn serve_v2(
    repo: &Repository,
    mode: ServiceMode,
    features: &Features,
    hidden: &HiddenRefs,
    input: &mut impl Read,
    output: &mut impl Write,
    cancel: &Cancellation,
) -> Result<(), Error> {
    let mut reader = wire::Reader::new(cancel);
    let hash = repo.object_hash();
    loop {
        let command = match reader.packet_or_eof(input)? {
            None | Some(wire::Packet::Flush) => return Ok(()),
            Some(wire::Packet::Data(b"command=fetch\n" | b"command=fetch")) => b"fetch".as_slice(),
            Some(wire::Packet::Data(b"command=ls-refs\n" | b"command=ls-refs")) => b"ls-refs",
            Some(wire::Packet::Data(b"command=bundle-uri\n" | b"command=bundle-uri"))
                if features.bundles.is_some() =>
            {
                b"bundle-uri"
            }
            Some(wire::Packet::Data(b"command=object-info\n" | b"command=object-info"))
                if features.object_info =>
            {
                b"object-info"
            }
            _ => return Err(Error::Protocol("invalid or unsupported Git v2 command")),
        };
        let mut count = 0;
        let mut acknowledged = false;
        let args = loop {
            match reader.packet(input)? {
                wire::Packet::Delimiter => break reader.lines(input)?,
                wire::Packet::Flush => break Vec::new(),
                wire::Packet::Data(data) if count < 258 => {
                    let cap = data.strip_suffix(b"\n").unwrap_or(data);
                    if let Some(names) = cap.strip_prefix(b"promisor-remote=") {
                        let mut seen = BTreeSet::new();
                        if acknowledged
                            || names.split(|&b| b == b';').any(|name| {
                                !features.promisors.names.contains(name) || !seen.insert(name)
                            })
                        {
                            return Err(Error::Protocol("invalid promisor-remote acknowledgment"));
                        }
                        acknowledged = true;
                    } else {
                        validate_capability(cap, hash, true)?;
                    }
                    count += 1;
                }
                wire::Packet::End | wire::Packet::Data(_) => {
                    return Err(Error::Protocol("invalid Git v2 capability packet"));
                }
            }
        };
        if command == b"bundle-uri" || command == b"object-info" {
            if command == b"object-info" {
                object_info(repo, &args, output, cancel)?;
            } else {
                if !args.is_empty() {
                    return Err(Error::Protocol("unexpected bundle-uri arguments"));
                }
                for record in features.bundles.iter().flatten() {
                    line(output, record)?;
                }
            }
            finish(output)?;
            if mode == ServiceMode::Stateless {
                return Ok(());
            }
            continue;
        }
        // A fetch can follow ls-refs on a long-lived connection. Resolve all
        // visible names and authorize the pack from one fresh fetch snapshot.
        // A direct lazy fetch on an allow-any server consumes no refs.
        // Otherwise keep one fresh snapshot, peeling only if an argument
        // or hidden-tip policy actually needs the peeled IDs.
        let fetch = command == b"fetch";
        let tags = args
            .iter()
            .any(|arg| arg == b"include-tag" || arg == b"peel");
        let direct = fetch
            && !tags
            && args
                .iter()
                .all(|arg| !arg.starts_with(b"want-ref ") && !arg.starts_with(b"deepen-not "))
            && repo.config_bool("uploadpack.allowanysha1inwant")? == Some(true);
        let snapshot = if direct {
            RemoteRefs {
                object_format: hash,
                refs: Vec::new(),
            }
        } else {
            let peels = if tags
                || (fetch && repo.config_bool("uploadpack.allowtipsha1inwant")? == Some(true))
            {
                local::Peels::Verify
            } else {
                local::Peels::Omit
            };
            local::list_with_peels(repo, cancel, peels)?
        };
        let (refs, hidden_tips) = hidden.filter(snapshot);
        let refs = &refs;
        if command == b"ls-refs" {
            ls_refs(refs, &args, output)?;
        } else {
            let mut request = Request::default();
            let mut wanted = BTreeMap::new();
            for arg in &args {
                let Some(name) = arg.strip_prefix(b"want-ref ") else {
                    request.argument(arg, hash, features.filter)?;
                    continue;
                };
                let valid_name = name.len() < 4096 && wire::ref_name(name).is_ok();
                let id = valid_name
                    .then(|| {
                        refs.refs
                            .binary_search_by(|r| r.name.as_slice().cmp(name))
                            .ok()
                            .and_then(|i| refs.refs[i].id)
                    })
                    .flatten();
                let reason = if !features.ref_in_want {
                    "want-ref is disabled"
                } else if let Some(id) = id {
                    if wanted.len() >= wire::MAX_REFS || request.wants.len() >= wire::MAX_REFS {
                        return Err(Error::Protocol("fetch negotiation exceeds object limit"));
                    }
                    if wanted.insert(name, id).is_none() {
                        request.wants.insert(id.oid());
                        continue;
                    }
                    "duplicate want-ref"
                } else {
                    "unknown ref"
                };
                let mut message = [b"ERR ".as_slice(), reason.as_bytes()].concat();
                if features.ref_in_want && valid_name {
                    message.push(b' ');
                    message.extend_from_slice(name);
                }
                line(output, &message)?;
                output.flush()?;
                return Err(Error::Protocol(reason));
            }
            authorize(repo, refs, &hidden_tips, &request, true, cancel)?;
            if request.done {
                let pack = prepare(repo, refs, &request, cancel)?;
                if pack.boundaries != request.shallow {
                    line(output, b"shallow-info\n")?;
                    write_shallows(output, &request.shallow, &pack.boundaries)?;
                    output.write_all(b"0001")?;
                }
                if !wanted.is_empty() {
                    line(output, b"wanted-refs\n")?;
                    for (name, id) in wanted {
                        line(
                            output,
                            &[id.to_string().as_bytes(), b" ", name, b"\n"].concat(),
                        )?;
                    }
                    output.write_all(b"0001")?;
                }
                line(output, b"packfile\n")?;
                failpoint("transport.upload-before-pack")?;
                pack.send(output, Some(packet_line_limit()), cancel)?;
            } else {
                line(output, b"acknowledgments\n")?;
                let known = common(repo, &request.haves, cancel)?;
                if known.is_empty() {
                    line(output, b"NAK\n")?;
                } else {
                    for id in known {
                        line(output, format!("ACK {}\n", ObjectId::from(id)).as_bytes())?;
                    }
                }
            }
            finish(output)?;
        }
        if mode == ServiceMode::Stateless {
            return Ok(());
        }
    }
}

fn object_info(
    repo: &Repository,
    args: &[Vec<u8>],
    output: &mut impl Write,
    cancel: &Cancellation,
) -> Result<(), Error> {
    let mut size = false;
    let mut kind = false;
    let mut ids = Vec::new();
    for arg in args {
        match arg.as_slice() {
            b"size" if !size => size = true,
            b"type" if !kind => kind = true,
            arg => ids.push(wire::id(
                repo.object_hash(),
                arg.strip_prefix(b"oid ")
                    .ok_or(Error::Protocol("invalid object-info argument"))?,
            )?),
        }
    }
    if size {
        line(output, b"size")?;
    }
    if kind {
        line(output, b"type")?;
    }
    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    for oid in ids {
        cancel.check()?;
        let mut record = ObjectId::from(oid).to_string();
        let object = match reader.read(oid) {
            Ok(obj) => Some(obj),
            Err(store::Error::MissingObject(_)) => None,
            Err(err) => return Err(err.into()),
        };
        if size {
            record.push(' ');
            if let Some(obj) = &object {
                record.push_str(&obj.data.len().to_string());
            }
        }
        if kind {
            record.push(' ');
            if let Some(obj) = object {
                record.push_str(match obj.kind {
                    ObjectKind::Blob => "blob",
                    ObjectKind::Tree => "tree",
                    ObjectKind::Commit => "commit",
                    ObjectKind::Tag => "tag",
                });
            }
        }
        line(output, record.as_bytes())?;
    }
    Ok(())
}

fn ls_refs(refs: &RemoteRefs, args: &[Vec<u8>], output: &mut impl Write) -> Result<(), Error> {
    let mut symrefs = false;
    let mut peel = false;
    let mut unborn = false;
    let mut prefixes = Vec::new();
    for arg in args {
        match arg.as_slice() {
            b"symrefs" => symrefs = true,
            b"peel" => peel = true,
            b"unborn" => unborn = true,
            arg => {
                let prefix = arg
                    .strip_prefix(b"ref-prefix ")
                    .ok_or(Error::Protocol("unknown ls-refs argument"))?;
                if prefixes.len() >= 1024 || prefix.iter().any(u8::is_ascii_control) {
                    return Err(Error::Protocol("invalid ls-refs prefixes"));
                }
                prefixes.push(prefix);
            }
        }
    }
    for r in &refs.refs {
        super::super::fetch_pack::bump_upload_ls_refs_steps(prefixes.len().max(1));
        if !prefixes.is_empty() && !prefixes.iter().any(|prefix| r.name.starts_with(prefix)) {
            continue;
        }
        let mut data = if let Some(id) = r.id {
            [id.to_string().as_bytes(), b" ", &r.name].concat()
        } else if unborn && r.symref_target.is_some() {
            [b"unborn ", &r.name[..]].concat()
        } else {
            continue;
        };
        if (symrefs || r.id.is_none())
            && let Some(target) = &r.symref_target
        {
            data.extend_from_slice(b" symref-target:");
            data.extend_from_slice(target);
        }
        if peel && let Some(peeled) = r.peeled {
            data.extend_from_slice(b" peeled:");
            data.extend_from_slice(peeled.to_string().as_bytes());
        }
        data.push(b'\n');
        line(output, &data)?;
    }
    finish(output)
}

fn validate_capability(cap: &[u8], hash: HashKind, v2: bool) -> Result<(), Error> {
    if super::valid_sid(cap)
        || cap.strip_prefix(b"object-format=") == Some(wire::format_name(hash))
        || cap.strip_prefix(b"agent=").is_some_and(|v| {
            !v.is_empty() && v.len() <= 4096 && v.iter().all(|b| b.is_ascii_graphic())
        })
        || (v2
            && cap
                .strip_prefix(b"server-option=")
                .is_some_and(|v| v.len() <= 4096 && v.iter().copied().all(server_option_byte)))
    {
        return Ok(());
    }
    Err(Error::Protocol("unsupported or malformed Git capability"))
}

#[derive(Default)]
struct Request {
    wants: BTreeSet<Oid>,
    haves: BTreeSet<Oid>,
    shallow: Boundaries,
    limit: Option<NonZeroU32>,
    relative: bool,
    since: Option<i64>,
    exclude: Vec<Vec<u8>>,
    filter: Option<Filter>,
    done: bool,
    include_tags: bool,
    ofs_delta: bool,
}

impl Request {
    fn argument(&mut self, data: &[u8], hash: HashKind, filter: bool) -> Result<(), Error> {
        let (key, value) = data
            .iter()
            .position(|&b| b == b' ')
            .map_or((data, None), |i| (&data[..i], Some(&data[i + 1..])));
        match (key, value) {
            (b"want", Some(id)) => insert(&mut self.wants, hash, id)?,
            (b"have", Some(id)) => insert(&mut self.haves, hash, id)?,
            (b"shallow", Some(id)) => insert(&mut self.shallow, hash, id)?,
            (b"deepen", Some(value)) if self.limit.is_none() => self.limit = Some(number(value)?),
            (b"deepen-relative", None) => self.relative = true,
            (b"deepen-since", Some(value)) if self.since.is_none() => {
                self.since = Some(number(value)?)
            }
            (b"deepen-not", Some(value)) if self.exclude.len() < 256 => {
                self.exclude.push(value.to_vec());
            }
            (b"filter", Some(value)) if filter && self.filter.is_none() => {
                self.filter = Some(Filter::parse(value)?);
            }
            (b"filter", _) => return Err(Error::InvalidFilter),
            (b"done", None) => self.done = true,
            (b"include-tag", None) => self.include_tags = true,
            (b"ofs-delta", None) => self.ofs_delta = true,
            (b"thin-pack" | b"wait-for-done" | b"no-progress", None) => {}
            _ => return Err(Error::Protocol("unsupported or malformed fetch argument")),
        }
        Ok(())
    }

    fn depth<'a>(&self, exclude: &'a [&'a [u8]]) -> Result<Depth<'a>, Error> {
        if let Some(limit) = self.limit {
            if self.since.is_some() || !exclude.is_empty() {
                return Err(Error::Protocol("incompatible deepen requests"));
            }
            Ok(match (self.relative, limit.get()) {
                (_, 2_147_483_647) => Depth::Complete,
                (true, _) => Depth::Relative(limit),
                (false, _) => Depth::Limit(limit),
            })
        } else if self.relative {
            Err(Error::Protocol("deepen-relative requires a depth"))
        } else {
            Ok(ShallowCut {
                since: self.since,
                exclude,
            }
            .depth())
        }
    }
}

fn number<T: std::str::FromStr>(bytes: &[u8]) -> Result<T, Error> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(Error::Protocol("invalid shallow depth or timestamp"))
}

fn insert(ids: &mut BTreeSet<Oid>, hash: HashKind, hex: &[u8]) -> Result<(), Error> {
    if ids.len() >= wire::MAX_REFS {
        return Err(Error::Protocol("fetch negotiation exceeds object limit"));
    }
    ids.insert(wire::id(hash, hex)?);
    Ok(())
}

fn authorize(
    repo: &Repository,
    refs: &RemoteRefs,
    hidden_tips: &BTreeSet<Oid>,
    request: &Request,
    v2: bool,
    cancel: &Cancellation,
) -> Result<(), Error> {
    if request.wants.is_empty() {
        return Err(Error::Protocol("fetch requires at least one want"));
    }
    let advertised: BTreeSet<_> = refs
        .refs
        .iter()
        .flat_map(|reference| [reference.id, reference.peeled])
        .flatten()
        .map(ObjectId::oid)
        .collect();
    let allow_any = repo
        .config_bool("uploadpack.allowanysha1inwant")?
        .unwrap_or(false);
    let allow_tip = repo
        .config_bool("uploadpack.allowtipsha1inwant")?
        .unwrap_or(false);
    let mut unadvertised: BTreeSet<_> = request
        .wants
        .difference(&advertised)
        .copied()
        .filter(|id| !(allow_tip && hidden_tips.contains(id)))
        .collect();
    if !allow_any && !unadvertised.is_empty() {
        if !v2
            && !repo
                .config_bool("uploadpack.allowreachablesha1inwant")?
                .unwrap_or(false)
        {
            return Err(Error::Protocol("fetch wanted an unadvertised object"));
        }
        let db = repo.inner.local_object_database()?;
        let mut reader = ReadSession::new(&db);
        let shallow = crate::transport::shallow::read(repo, repo.inner.shared())?;
        let mut pending: Vec<_> = advertised.iter().copied().collect();
        // A promisor read commonly targets HEAD's tree or one of its
        // leaves. Start there, and check each link before descending.
        // Only the visible ref snapshot can supply the starting points.
        if let Some(head) = refs
            .refs
            .first()
            .filter(|r| r.name == b"HEAD")
            .and_then(|r| r.id)
            && let Ok(index) = pending.binary_search(&head.oid())
        {
            let last = pending.len() - 1;
            pending.swap(index, last);
        }
        let mut seen = advertised;
        'walk: while let Some(id) = pending.pop() {
            cancel.check()?;
            let object = reader.read(id)?;
            let links = local::scoped_links(repo.object_hash(), id, &object, &shallow)?;
            // Commit links put the root tree before parents. Reverse the
            // stack insertion order so history follows the snapshot.
            for (target, kind) in links.into_iter().rev() {
                if seen.insert(target) {
                    if seen.len() > store::pack::MAX_PACK_OBJECTS {
                        return Err(Error::Protocol(
                            "fetch want reachability exceeds object limit",
                        ));
                    }
                    if unadvertised.remove(&target) && unadvertised.is_empty() {
                        break 'walk;
                    }
                    if kind != ObjectKind::Blob {
                        pending.push(target);
                    }
                }
            }
        }
        if !unadvertised.is_empty() {
            return Err(Error::Protocol("fetch wanted an unreachable object"));
        }
    }
    // Resolve cut points as named refs before passing them to the history walker.
    for exclude in &request.exclude {
        if ![
            exclude.clone(),
            [b"refs/heads/".as_slice(), exclude].concat(),
            [b"refs/tags/".as_slice(), exclude].concat(),
        ]
        .iter()
        .any(|candidate| {
            refs.refs
                .iter()
                .any(|r| r.name == *candidate && r.id.is_some())
        }) {
            return Err(Error::Protocol("deepen-not must name an advertised ref"));
        }
    }
    Ok(())
}

fn common(
    repo: &Repository,
    haves: &BTreeSet<Oid>,
    cancel: &Cancellation,
) -> Result<BTreeSet<Oid>, Error> {
    let db = repo.inner.local_object_database()?;
    let mut reader = ReadSession::new(&db);
    let mut common = BTreeSet::new();
    for &id in haves {
        cancel.check()?;
        match reader.read(id) {
            Ok(object) if object.kind == ObjectKind::Commit => {
                common.insert(id);
            }
            Ok(_) | Err(store::Error::MissingObject(_)) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(common)
}

struct Pack {
    data: PackData,
    boundaries: Boundaries,
}

enum PackData {
    Buffered(Vec<u8>),
    Selected(Box<local::SelectedPack>),
}

struct Response<'a, W> {
    output: &'a mut W,
    band: Option<usize>,
    mid_pack_checked: bool,
}

impl<W: Write> Write for Response<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Some(limit) = self.band {
            sideband(self.output, 1, bytes, limit).map_err(std::io::Error::other)?;
        } else {
            self.output.write_all(bytes)?;
        }
        if !self.mid_pack_checked && !bytes.is_empty() {
            self.mid_pack_checked = true;
            failpoint("transport.upload-mid-pack").map_err(std::io::Error::other)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.output.flush()
    }
}

impl Pack {
    fn send(
        self,
        output: &mut impl Write,
        band: Option<usize>,
        cancel: &Cancellation,
    ) -> Result<(), Error> {
        let mut response = Response {
            output,
            band,
            mid_pack_checked: false,
        };
        match self.data {
            PackData::Buffered(bytes) => {
                // Split the initial header from the body so mid-pack failpoints
                // deterministically cut after partial pack bytes are on the wire.
                let split = bytes.len().min(12);
                if split > 0 {
                    response.write_all(&bytes[..split])?;
                }
                if split < bytes.len() {
                    response.write_all(&bytes[split..])?;
                }
            }
            PackData::Selected(selected) => {
                selected.write(&mut response, cancel)?;
            }
        }
        Ok(())
    }
}

fn boundaries(
    repo: &Repository,
    request: &Request,
    cancel: &Cancellation,
) -> Result<Boundaries, Error> {
    let exclude: Vec<_> = request.exclude.iter().map(Vec::as_slice).collect();
    local::select_boundaries(
        repo,
        &request.wants,
        &request.shallow,
        request.depth(&exclude)?,
        cancel,
    )
}

fn prepare(
    repo: &Repository,
    refs: &RemoteRefs,
    request: &Request,
    cancel: &Cancellation,
) -> Result<Pack, Error> {
    let boundaries = boundaries(repo, request, cancel)?;
    let tags = if request.include_tags {
        refs.refs.iter().filter(|r| r.peeled.is_some()).collect()
    } else {
        Vec::new()
    };
    // A shallow have does not imply the client already holds its parents.
    let mut known = common(repo, &request.haves, cancel)?;
    if request.shallow != boundaries {
        known.clear();
    }
    if !crate::transport::promisor::configured(&repo.inner) {
        let selected = if let Some(filter) = request.filter.as_ref() {
            Some(local::SelectedPack::select_filtered(
                repo,
                &request.wants,
                &known,
                &boundaries,
                &tags,
                filter,
                request.ofs_delta,
                cancel,
            )?)
        } else {
            local::SelectedPack::select(
                repo,
                &request.wants,
                &known,
                &boundaries,
                &tags,
                request.ofs_delta,
                cancel,
            )?
        };
        if let Some(selected) = selected {
            return Ok(Pack {
                data: PackData::Selected(Box::new(selected)),
                boundaries,
            });
        }
    }
    let bytes = push::encode_pack(
        repo,
        request.wants.iter().copied(),
        &boundaries,
        &tags,
        push::PackSelection {
            bitmap: request.shallow.is_empty(),
            ofs_delta: request.ofs_delta,
            filter: request.filter.as_ref(),
            haves: &known,
            promisor_options: None,
        },
        cancel,
    )?;
    Ok(Pack {
        data: PackData::Buffered(bytes),
        boundaries,
    })
}

fn write_shallows(out: &mut impl Write, old: &Boundaries, new: &Boundaries) -> Result<(), Error> {
    for id in new.difference(old) {
        line(out, format!("shallow {}\n", ObjectId::from(*id)).as_bytes())?;
    }
    for id in old.difference(new) {
        line(
            out,
            format!("unshallow {}\n", ObjectId::from(*id)).as_bytes(),
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn serve_legacy(
    repo: &Repository,
    mode: ServiceMode,
    filter: bool,
    refs: &RemoteRefs,
    hidden_tips: &BTreeSet<Oid>,
    input: &mut impl Read,
    output: &mut impl Write,
    cancel: &Cancellation,
) -> Result<(), Error> {
    let mut reader = wire::Reader::new(cancel);
    let hash = refs.object_format;
    let mut request = Request::default();
    let mut band = None;
    let mut multi = false;
    let mut budget = 16 * 1024 * 1024usize;
    let mut initial = true;
    loop {
        let data = match reader.packet_or_eof(input)? {
            None if initial => return Ok(()),
            Some(wire::Packet::Flush) => break,
            Some(wire::Packet::Data(data)) => data.strip_suffix(b"\n").unwrap_or(data),
            _ => return Err(Error::Protocol("incomplete legacy want list")),
        };
        budget = budget
            .checked_sub(data.len() + 4)
            .ok_or(Error::Protocol("legacy wants exceed limit"))?;
        if initial {
            let Some(want) = data.strip_prefix(b"want ") else {
                return Err(Error::Protocol("legacy fetch must start with want"));
            };
            let cut = want.iter().position(|&b| b == b' ').unwrap_or(want.len());
            insert(&mut request.wants, hash, &want[..cut])?;
            for cap in want[cut..]
                .split(|&b| b == b' ')
                .filter(|cap| !cap.is_empty())
            {
                match cap {
                    b"side-band-64k" => band = Some(packet_line_limit()),
                    b"side-band" => band = Some(1000),
                    b"multi_ack_detailed" => multi = true,
                    b"deepen-since" | b"deepen-not" | b"shallow" => {}
                    b"filter" if filter => {}
                    b"deepen-relative" | b"no-progress" | b"include-tag" | b"ofs-delta"
                    | b"thin-pack" => {
                        request.argument(cap, hash, filter)?;
                    }
                    cap => validate_capability(cap, hash, false)?,
                }
            }
            initial = false;
        } else {
            request.argument(data, hash, filter)?;
        }
    }
    if initial {
        return Ok(());
    }
    authorize(repo, refs, hidden_tips, &request, false, cancel)?;
    if request.limit.is_some() || request.since.is_some() || !request.exclude.is_empty() {
        let next = boundaries(repo, &request, cancel)?;
        write_shallows(output, &request.shallow, &next)?;
        finish(output)?;
    }
    let mut round = BTreeSet::new();
    let mut last = None;
    loop {
        match reader.packet_or_eof(input)? {
            None if mode == ServiceMode::Stateless => return Ok(()),
            Some(wire::Packet::Data(b"done" | b"done\n")) => break,
            Some(wire::Packet::Data(data)) => {
                let have = data
                    .strip_suffix(b"\n")
                    .unwrap_or(data)
                    .strip_prefix(b"have ")
                    .ok_or(Error::Protocol("expected legacy have or done"))?;
                insert(&mut round, hash, have)?;
                insert(&mut request.haves, hash, have)?;
            }
            Some(wire::Packet::Flush) => {
                for id in common(repo, &round, cancel)? {
                    last = Some(id);
                    if multi {
                        line(
                            output,
                            format!("ACK {} common\n", ObjectId::from(id)).as_bytes(),
                        )?;
                    }
                }
                round.clear();
                if last.is_none() || multi {
                    line(output, b"NAK\n")?;
                } else if let Some(id) = last {
                    line(output, format!("ACK {}\n", ObjectId::from(id)).as_bytes())?;
                }
                output.flush()?;
                if mode == ServiceMode::Stateless {
                    return Ok(());
                }
            }
            _ => return Err(Error::Protocol("incomplete legacy fetch negotiation")),
        }
    }
    let pack = prepare(repo, refs, &request, cancel)?;
    last = common(repo, &round, cancel)?.last().copied().or(last);
    if let Some(id) = last {
        line(output, format!("ACK {}\n", ObjectId::from(id)).as_bytes())?;
    } else {
        line(output, b"NAK\n")?;
    }
    failpoint("transport.upload-before-pack")?;
    pack.send(output, band, cancel)?;
    if band.is_some() {
        finish(output)?;
    } else {
        output.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use rgit_kernel::pktline;

    use super::*;
    use crate::write::{self, CommitRequest, InitOptions, Signature};

    fn sig(sec: i64) -> Signature {
        Signature {
            name: b"UploadTest".to_vec(),
            email: b"upload@example.invalid".to_vec(),
            seconds: sec,
            offset_minutes: 0,
        }
    }

    fn seed_repo(
        root: &std::path::Path,
    ) -> Result<(Repository, ObjectId, ObjectId), Box<dyn std::error::Error>> {
        let work = write::init(root, &InitOptions::default())?;
        fs::write(root.join("a.txt"), b"alpha\n")?;
        work.add(&[crate::BStr::new(b"a.txt")])?;
        let c1 = work
            .commit(&CommitRequest {
                message: b"first\n".to_vec(),
                author: sig(1_700_000_000),
                committer: sig(1_700_000_000),
                allow_empty: false,
            })?
            .id;
        fs::write(root.join("b.txt"), b"beta\n")?;
        work.add(&[crate::BStr::new(b"b.txt")])?;
        let c2 = work
            .commit(&CommitRequest {
                message: b"second\n".to_vec(),
                author: sig(1_700_000_100),
                committer: sig(1_700_000_100),
                allow_empty: false,
            })?
            .id;
        let repo = super::super::open(root)?;
        Ok((repo, c1, c2))
    }

    #[test]
    fn protocol_negotiation_and_hidden_refs_rules() {
        assert_eq!(Protocol::negotiate(b""), Protocol::V0);
        assert_eq!(Protocol::negotiate(b"version=1"), Protocol::V1);
        assert_eq!(Protocol::negotiate(b"version=1:version=2"), Protocol::V2);
        assert_eq!(
            Protocol::negotiate(b"foo=bar:version=2:version=1"),
            Protocol::V2
        );
        assert_eq!(Protocol::negotiate(b"version=99"), Protocol::V0);

        let hidden = HiddenRefs(vec![
            b"refs/internal/".to_vec(),
            b"!refs/internal/public".to_vec(),
            b"^refs/secret".to_vec(),
        ]);
        assert!(hidden.is_hidden(b"refs/internal/private"));
        assert!(!hidden.is_hidden(b"refs/internal/public"));
        assert!(!hidden.is_hidden(b"refs/internal/public/sub"));
        assert!(hidden.is_hidden(b"refs/secret"));
        assert!(hidden.is_hidden(b"refs/secret/deep"));
        assert!(!hidden.is_hidden(b"refs/heads/main"));
    }

    #[test]
    fn capability_and_request_argument_validation() -> Result<(), Box<dyn std::error::Error>> {
        assert!(validate_capability(b"object-format=sha1", HashKind::Sha1, true).is_ok());
        assert!(validate_capability(b"object-format=sha256", HashKind::Sha1, true).is_err());
        assert!(validate_capability(b"agent=rgit/0.1", HashKind::Sha1, false).is_ok());
        assert!(validate_capability(b"server-option=ok", HashKind::Sha1, true).is_ok());
        assert!(validate_capability(b"server-option=ok", HashKind::Sha1, false).is_err());
        assert!(validate_capability(b"unknown-cap", HashKind::Sha1, true).is_err());

        let mut req = Request::default();
        let oid_hex = b"1111111111111111111111111111111111111111";
        req.argument(
            &[b"want ".as_slice(), oid_hex].concat(),
            HashKind::Sha1,
            false,
        )?;
        req.argument(
            &[b"have ".as_slice(), oid_hex].concat(),
            HashKind::Sha1,
            false,
        )?;
        req.argument(b"deepen 3", HashKind::Sha1, false)?;
        req.argument(b"deepen-relative", HashKind::Sha1, false)?;
        req.argument(b"done", HashKind::Sha1, false)?;
        assert_eq!(req.wants.len(), 1);
        assert_eq!(req.haves.len(), 1);
        assert!(req.done);
        assert_eq!(
            req.depth(&[])?,
            Depth::Relative(NonZeroU32::new(3).ok_or("non-zero")?)
        );

        // Filter rejected when disabled; accepted when enabled.
        assert!(matches!(
            req.argument(b"filter blob:none", HashKind::Sha1, false),
            Err(Error::InvalidFilter)
        ));
        req.argument(b"filter blob:none", HashKind::Sha1, true)?;
        assert!(req.filter.is_some());

        // Incompatible deepen + deepen-since fails.
        req.argument(b"deepen-since 1700000000", HashKind::Sha1, true)?;
        assert!(req.depth(&[]).is_err());
        Ok(())
    }

    fn pkt_push(buf: &mut Vec<u8>, data: &[u8]) -> Result<(), Error> {
        pktline::append(buf, data).map_err(Error::from)
    }

    #[test]
    fn upload_pack_v2_advertise_ls_refs_and_fetch_roundtrip()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (repo, _c1, c2) = seed_repo(dir.path())?;

        // Advertise v2 capabilities.
        let mut ad = Vec::new();
        upload_pack(
            &repo,
            Protocol::V2,
            ServiceMode::Advertise,
            &mut std::io::empty(),
            &mut ad,
        )?;
        let ad_str = String::from_utf8_lossy(&ad);
        assert!(ad_str.contains("version 2\n"));
        assert!(ad_str.contains("ls-refs=unborn\n"));
        assert!(ad_str.contains("object-format=sha1\n"));

        // Stateless ls-refs.
        let mut req = Vec::new();
        pkt_push(&mut req, b"command=ls-refs\n")?;
        req.extend_from_slice(b"0001");
        pkt_push(&mut req, b"symrefs\n")?;
        pkt_push(&mut req, b"peel\n")?;
        req.extend_from_slice(b"0000");
        let mut out = Vec::new();
        upload_pack(
            &repo,
            Protocol::V2,
            ServiceMode::Stateless,
            &mut req.as_slice(),
            &mut out,
        )?;
        let ls_str = String::from_utf8_lossy(&out);
        assert!(ls_str.contains(&format!("{c2} HEAD symref-target:refs/heads/")));

        // Stateless fetch for c2 with done produces a valid packfile section.
        let mut fetch_req = Vec::new();
        pkt_push(&mut fetch_req, b"command=fetch\n")?;
        fetch_req.extend_from_slice(b"0001");
        pkt_push(&mut fetch_req, b"ofs-delta\n")?;
        pkt_push(&mut fetch_req, format!("want {c2}\n").as_bytes())?;
        pkt_push(&mut fetch_req, b"done\n")?;
        fetch_req.extend_from_slice(b"0000");
        let mut pack_out = Vec::new();
        upload_pack(
            &repo,
            Protocol::V2,
            ServiceMode::Stateless,
            &mut fetch_req.as_slice(),
            &mut pack_out,
        )?;
        assert!(pack_out.windows(9).any(|w| w == b"packfile\n"));
        assert!(pack_out.windows(4).any(|w| w == b"PACK"));

        // Unadvertised / unreachable object must be refused.
        let mut bad_req = Vec::new();
        pkt_push(&mut bad_req, b"command=fetch\n")?;
        bad_req.extend_from_slice(b"0001");
        pkt_push(
            &mut bad_req,
            b"want ffffffffffffffffffffffffffffffffffffffff\n",
        )?;
        pkt_push(&mut bad_req, b"done\n")?;
        bad_req.extend_from_slice(b"0000");
        let mut bad_out = Vec::new();
        assert!(
            upload_pack(
                &repo,
                Protocol::V2,
                ServiceMode::Stateless,
                &mut bad_req.as_slice(),
                &mut bad_out
            )
            .is_err()
        );

        // Legacy v0/v1 advertise and stateless fetch.
        let mut v1_ad = Vec::new();
        upload_pack(
            &repo,
            Protocol::V1,
            ServiceMode::Advertise,
            &mut std::io::empty(),
            &mut v1_ad,
        )?;
        assert!(v1_ad.windows(10).any(|w| w == b"version 1\n"));
        let mut legacy_req = Vec::new();
        pkt_push(
            &mut legacy_req,
            format!("want {c2} side-band-64k ofs-delta\n").as_bytes(),
        )?;
        legacy_req.extend_from_slice(b"0000");
        pkt_push(&mut legacy_req, b"done\n")?;
        let mut legacy_out = Vec::new();
        upload_pack(
            &repo,
            Protocol::V0,
            ServiceMode::Stateless,
            &mut legacy_req.as_slice(),
            &mut legacy_out,
        )?;
        assert!(legacy_out.windows(4).any(|w| w == b"NAK\n"));
        assert!(legacy_out.windows(4).any(|w| w == b"PACK"));
        Ok(())
    }

    #[test]
    fn upload_pack_refuses_pack_objects_hook_and_disabled_want_ref()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (repo, _c1, _c2) = seed_repo(dir.path())?;

        // want-ref refused when uploadpack.allowRefInWant is false.
        let mut req = Vec::new();
        pkt_push(&mut req, b"command=fetch\n")?;
        req.extend_from_slice(b"0001");
        pkt_push(&mut req, b"want-ref refs/heads/master\n")?;
        pkt_push(&mut req, b"done\n")?;
        req.extend_from_slice(b"0000");
        let mut out = Vec::new();
        assert!(
            upload_pack(
                &repo,
                Protocol::V2,
                ServiceMode::Stateless,
                &mut req.as_slice(),
                &mut out
            )
            .is_err()
        );
        assert!(out.windows(4).any(|w| w == b"ERR "));

        // packObjectsHook refused before advertising.
        fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(".git/config"))?
            .write_all(b"\n[uploadpack]\n\tpackObjectsHook = /bin/true\n")?;
        let hooked = super::super::open(dir.path())?;
        let mut ad = Vec::new();
        assert!(matches!(
            upload_pack(
                &hooked,
                Protocol::V2,
                ServiceMode::Advertise,
                &mut std::io::empty(),
                &mut ad
            ),
            Err(Error::Protocol("unsupported upload-pack pack hook"))
        ));
        assert!(ad.is_empty());
        Ok(())
    }
}
