//! Git bundle headers and validated object interchange.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom, Write},
};

use rgit_kernel::{
    bundle::{capability_delimiter, capability_key_byte, capability_value_byte},
    oid::{HashKind, ObjectKind, Oid},
    refname::validate_refname,
};

use crate::{
    BStr, Error, ObjectId, Reference, Repository,
    inspection::store_corrupt,
    store::{
        loose::checksum,
        odb::{Object, ReadSession},
        pack::{
            transfer::{IndexedPack, encode_index, index_pack_from},
            write::{HEADER, PackWriter},
        },
    },
    transport::{
        Cancellation,
        promisor::Filter,
        quarantine::{Quarantine, links},
    },
    write::{failpoint, object::check_object_store},
};

const MAX_HEADER: u64 = 8 * 1024 * 1024;
pub(crate) const MAX_PACK: u64 = 512 * 1024 * 1024;
pub(crate) const MAX_OBJECTS: usize = 262_144;
const MAX_LINKS: usize = 4_000_000;
// The streaming verifier discards each adjacency list before the next
// object. Bound cumulative work independently of buffered graph storage.
pub(crate) const MAX_STREAMED_LINKS: usize = 16 * 1024 * 1024;

pub struct BundleHeader {
    pub prerequisites: Vec<ObjectId>,
    pub heads: Vec<Reference>,
    hash: HashKind,
    pub(crate) filter: Option<Filter>,
}

impl BundleHeader {
    pub fn object_format(&self) -> &'static str {
        match self.hash {
            HashKind::Sha1 => "sha1",
            HashKind::Sha256 => "sha256",
        }
    }

    pub fn filter(&self) -> Option<impl std::fmt::Display> {
        self.filter.clone()
    }

    /// Read the header and leave the file positioned at the start of the pack.
    pub fn read(file: &mut File) -> Result<Self, Error> {
        let mut reader = BufReader::new(file.take(MAX_HEADER));
        let header = parse_header(&mut reader)?;
        let consumed = MAX_HEADER - reader.get_ref().limit() - reader.buffer().len() as u64;
        file.seek(SeekFrom::Start(consumed))?;
        Ok(header)
    }
}

struct BundleSelection {
    heads: BTreeMap<Vec<u8>, Oid>,
    head_order: Vec<Vec<u8>>,
    // All positive revisions participate in the walk. Only named refs
    // (including HEAD) can appear in the bundle advertisement.
    tips: Vec<Oid>,
    exclusions: Vec<Oid>,
    max_count: Option<usize>,
    filter: Option<Filter>,
}

impl Repository {
    fn bundle_selection(&self, revisions: &[Vec<u8>]) -> Result<BundleSelection, Error> {
        // Resolve the whole argument list against one view. Opening a
        // fresh ODB and searching packed-refs for each name makes many
        // explicit tips much more expensive than the equivalent --branches.
        let db = self.inner.object_database()?;
        let mut reader = ReadSession::new(&db);
        let view = self.inner.open_ref_view()?;
        let mut resolve = |name: &[u8]| -> Result<_, Error> {
            if name.contains(&b':') {
                return Ok((self.resolve(BStr::new(name))?.oid(), None));
            }
            if name == b"@" {
                // Unlike literal HEAD, @ advertises the current branch when attached.
                let (branch, target) = self.inner.head_in(&view)?;
                let id = target.ok_or_else(|| crate::store::Error::MissingRef(name.to_vec()))?;
                reader.read(id)?;
                return Ok((id, Some(branch.unwrap_or_else(|| b"HEAD".to_vec()))));
            }
            Ok(self
                .inner
                .resolve_named_with_refs(name, &view, &mut reader)?)
        };
        let mut heads = BTreeMap::new();
        let mut head_order = Vec::new();
        let mut tips = Vec::new();
        let mut advertise = |name: Vec<u8>, id| {
            if heads.insert(name.clone(), id).is_none() {
                head_order.push(name);
            }
        };
        let mut exclusions = Vec::new();
        let mut filter = None;
        let mut negative = false;
        let mut max_count = None;
        let mut selection = crate::rev_list::RefSelection::default();
        let mut args = revisions.iter();
        while let Some(arg) = args.next() {
            if arg == b"--not" {
                negative = !negative;
                continue;
            }
            let mut parts = arg.splitn(2, |&byte| byte == b'=');
            let flag = parts.next().unwrap_or_default();
            let pattern = parts.next();
            let namespace: Option<&[u8]> = match flag {
                b"--exclude" if pattern.is_some() => {
                    selection.exclude(pattern.unwrap_or_default());
                    continue;
                }
                b"--all" if pattern.is_none() => Some(b""),
                b"--glob" if pattern.is_some() => Some(b""),
                b"--branches" => Some(b"refs/heads/"),
                b"--tags" => Some(b"refs/tags/"),
                b"--remotes" => Some(b"refs/remotes/"),
                _ => None,
            };
            if let Some(namespace) = namespace {
                for reference in selection.select(
                    self,
                    namespace,
                    pattern.unwrap_or_default(),
                    flag == b"--all",
                )? {
                    if negative {
                        exclusions.push(reference.id.oid());
                    } else {
                        tips.push(reference.id.oid());
                        advertise(reference.name, reference.id.oid());
                    }
                }
                continue;
            }
            match arg.as_slice() {
                arg if arg.starts_with(b"--filter=") => {
                    if filter.is_some() {
                        return Err(Error::UnsupportedCapability("multiple bundle filters"));
                    }
                    filter = Some(Filter::parse_simple(&arg[9..]).map_err(boxed)?);
                }
                arg if arg.starts_with(b"--max-count=")
                    || arg.starts_with(b"-n")
                    || (arg.starts_with(b"-") && arg.get(1).is_some_and(u8::is_ascii_digit)) =>
                {
                    let digits = if arg == b"-n" {
                        args.next()
                            .ok_or(Error::UnsupportedCapability(
                                "missing bundle revision count",
                            ))?
                            .as_slice()
                    } else {
                        arg.strip_prefix(b"--max-count=")
                            .or_else(|| arg.strip_prefix(b"-n"))
                            .unwrap_or(&arg[1..])
                    };
                    max_count = Some(
                        std::str::from_utf8(digits)
                            .ok()
                            .and_then(|s| s.parse::<usize>().ok())
                            .ok_or(Error::UnsupportedCapability("bundle revision count"))?,
                    );
                }
                arg if arg.starts_with(b"-") => {
                    return Err(Error::UnsupportedCapability("bundle revision option"));
                }
                arg => {
                    let mut name = arg;
                    let mut exclude = negative;
                    if let Some(rest) = arg.strip_prefix(b"^") {
                        exclude = !exclude;
                        name = rest;
                    } else if let Some(index) = arg.windows(2).position(|bytes| bytes == b"..") {
                        let left = default_head(&arg[..index]);
                        let right = default_head(&arg[index + 2..]);
                        let (base, tip) = if negative {
                            (right, left)
                        } else {
                            (left, right)
                        };
                        exclusions.push(resolve(base)?.0);
                        name = tip;
                        exclude = false;
                    }
                    if exclude {
                        exclusions.push(resolve(name)?.0);
                        continue;
                    }
                    let (id, full) = resolve(name)?;
                    failpoint("bundle.tip-resolved")?;
                    tips.push(id);
                    if let Some(full) = full {
                        advertise(full, id);
                    }
                }
            }
        }
        Ok(BundleSelection {
            heads,
            head_order,
            tips,
            exclusions,
            max_count,
            filter,
        })
    }

    pub fn create_bundle(&self, revisions: &[Vec<u8>]) -> Result<Vec<u8>, Error> {
        self.create_bundle_version(revisions, None)
    }

    pub fn create_bundle_version(
        &self,
        revisions: &[Vec<u8>],
        version: Option<u8>,
    ) -> Result<Vec<u8>, Error> {
        let common = self.common_anchor()?;
        check_object_store(&common)?;
        if common.lstat(b"shallow")?.is_some() {
            return Err(Error::UnsupportedHistory(
                "creating a bundle from shallow history",
            ));
        }
        let db = self.inner.local_object_database()?;
        let mut reader = ReadSession::new(&db);
        let BundleSelection {
            mut heads,
            head_order,
            mut tips,
            exclusions,
            max_count,
            filter,
        } = self.bundle_selection(revisions)?;
        let hash = self.object_hash();
        let version = version.unwrap_or(if hash == HashKind::Sha1 && filter.is_none() {
            2
        } else {
            3
        });
        if version != 3 && !(version == 2 && hash == HashKind::Sha1 && filter.is_none()) {
            return Err(Error::UnsupportedCapability(
                "bundle version for this object format or filter",
            ));
        }
        // Only commits at the boundary of the positive history are
        // prerequisites. Excluding an unrelated tip must not omit blobs
        // shared with that tip but absent from the receiver's history.
        let mut boundary = Vec::new();
        if !exclusions.is_empty() || max_count.is_some() {
            let mut commits = BTreeSet::new();
            let excluded_ids: BTreeSet<_> = exclusions.into_iter().collect();
            heads.retain(|_, id| !excluded_ids.contains(id));
            tips.retain(|id| !excluded_ids.contains(id));
            let mut specs = Vec::new();
            for id in &tips {
                let (target, object) = reader.peel(*id, None)?;
                if object.kind == ObjectKind::Commit && commits.insert(target) {
                    specs.push(ObjectId::from(target).to_string());
                }
            }
            if !specs.is_empty() {
                for id in excluded_ids {
                    let (target, object) = reader.peel(id, None)?;
                    if object.kind == ObjectKind::Commit {
                        specs.push(format!("^{}", ObjectId::from(target)));
                    }
                }
                let listing = self.rev_list(
                    &specs
                        .iter()
                        .map(|s| BStr::new(s.as_bytes()))
                        .collect::<Vec<_>>(),
                    &crate::rev_list::RevListOptions {
                        boundary: true,
                        max_count,
                        ..Default::default()
                    },
                    crate::GraphLimits::default(),
                )?;
                for commit in listing.commits {
                    commits.remove(&commit.id.oid());
                }
                heads.retain(|_, id| !commits.contains(id));
                tips.retain(|id| !commits.contains(id));
                boundary.extend(listing.boundary.into_iter().map(|id| id.oid()));
            }
        }
        if heads.is_empty() {
            return Err(store_corrupt("Refusing to create empty bundle."));
        }
        let mut output = if version == 2 {
            b"# v2 git bundle\n".to_vec()
        } else {
            match hash {
                HashKind::Sha1 => b"# v3 git bundle\n@object-format=sha1\n".to_vec(),
                HashKind::Sha256 => b"# v3 git bundle\n@object-format=sha256\n".to_vec(),
            }
        };
        if let Some(filter) = &filter {
            writeln!(output, "@filter={filter}")?;
        }
        for &id in &boundary {
            // Git comments each prerequisite with its commit subject.
            let object = reader.read(id)?;
            let message = object
                .data
                .windows(2)
                .position(|pair| pair == b"\n\n")
                .map_or(&[][..], |start| &object.data[start + 2..]);
            write!(output, "-{}", ObjectId::from(id))?;
            let subject = crate::shortlog::subject(message);
            if !subject.is_empty() {
                output.push(b' ');
                output.extend_from_slice(&subject);
            }
            output.push(b'\n');
        }
        for (name, oid) in head_order
            .into_iter()
            .filter_map(|name| heads.get(&name).copied().map(|id| (name, id)))
        {
            write!(output, "{} ", ObjectId::from(oid))?;
            output.extend_from_slice(&name);
            output.push(b'\n');
        }
        output.push(b'\n');
        if filter.is_none() && self.bundle_range_pack(&tips, &boundary, &mut output)? {
            return Ok(output);
        }
        let excluded = closure(
            hash,
            &mut reader,
            boundary,
            &mut WalkChecks {
                boundary_only: true,
                ..WalkChecks::default()
            },
        )?;
        // A tag can outlive the exclusion of its peeled commit. Only a
        // declared boundary guarantees that a receiver has that target.
        // Otherwise walk the tag's links, even on a disjoint history.
        let pending = tips.into_iter().map(|id| (id, None)).collect();
        let mut pack = Pack::new();
        let mut done = BTreeMap::new();
        walk(
            hash,
            &mut reader,
            pending,
            &mut done,
            |id, object| pack.add(id, object),
            &excluded,
            &mut WalkChecks {
                filter: filter.as_ref(),
                omit_present: true,
                ..WalkChecks::default()
            },
        )?;
        let (bytes, _, _) = pack.finish(hash)?;
        output.extend_from_slice(&bytes);
        Ok(output)
    }

    /// Check the transport envelope and local prerequisites. Incremental
    /// verification needs no walk below the advertised commits: a receiver
    /// may have just unbundled them without publishing a single ref. Full
    /// delta and link validation always precedes installation in unbundle.
    pub fn verify_bundle(&self, mut file: File) -> Result<BundleHeader, Error> {
        let header = BundleHeader::read(&mut file)?;
        if header.prerequisites.is_empty() {
            self.decode_bundle(&header, file, None)?;
            return Ok(header);
        }
        if header.hash != self.object_hash() {
            return Err(Error::UnsupportedCapability(
                "bundle object format differs from repository",
            ));
        }
        let db = self.inner.local_object_database()?;
        let mut reader = ReadSession::new(&db);
        for id in &header.prerequisites {
            let commit = reader.read(id.oid())?;
            if commit.kind != ObjectKind::Commit {
                return Err(store_corrupt("Bundle prerequisite is not a commit"));
            }
            links(header.hash, &commit).map_err(boxed)?;
        }
        verify_pack_envelope(&mut file, header.hash)?;
        Ok(header)
    }

    /// Validate and publish objects through pack quarantine, without updating refs.
    pub fn unbundle(&self, file: File) -> Result<BundleHeader, Error> {
        let _fsync = self.enter_fsync_policy()?;
        self.install_bundle(file, None, None, || Ok(()))
    }

    pub(crate) fn unbundle_transport(
        &self,
        file: File,
        filter: Option<Filter>,
        cancellation: Option<&Cancellation>,
        configure: impl FnOnce() -> Result<(), Error>,
    ) -> Result<BundleHeader, Error> {
        self.install_bundle(file, Some(filter), cancellation, configure)
    }

    fn install_bundle(
        &self,
        mut file: File,
        transfer_filter: Option<Option<Filter>>,
        cancellation: Option<&Cancellation>,
        configure: impl FnOnce() -> Result<(), Error>,
    ) -> Result<BundleHeader, Error> {
        let common = self.common_anchor()?;
        check_object_store(&common)?;
        let objects = common.sub(b"objects")?;
        objects.sub(b"pack")?;
        let header = BundleHeader::read(&mut file)?;
        if header.filter.is_some()
            && transfer_filter
                .as_ref()
                .is_some_and(|filter| &header.filter != filter)
        {
            return Err(Error::UnsupportedCapability(
                "bundle filter differs from the requested transfer",
            ));
        }
        let start = file.stream_position()?;
        let decoded = self.decode_bundle(&header, file.try_clone()?, cancellation);
        let stream = decoded.as_ref().is_err_and(streamable_limit)
            && header.filter.is_none()
            && transfer_filter.is_none()
            && !header.prerequisites.is_empty();
        let (staging, hash, index) = if stream {
            file.seek(SeekFrom::Start(start))?;
            let staging = Quarantine::new(&objects).map_err(boxed)?;
            let (hash, index) = self.stage_incremental(&header, file, &staging)?;
            (staging, hash, index)
        } else {
            let (indexed, input) = decoded?;
            let staging = Quarantine::new(&objects).map_err(boxed)?;
            let thin = indexed.records.iter().any(|record| {
                record
                    .delta
                    .is_some_and(|(base, _)| !indexed.objects.contains_key(&base))
            });
            let (bytes, hash, index) = if thin {
                drop(input);
                let mut full = Pack::new();
                for (id, object) in indexed.objects {
                    check_cancel(cancellation)?;
                    full.0.add(id, object)?;
                }
                full.finish(header.hash)?
            } else {
                (input, indexed.hash, indexed.index)
            };

            let mut destination = staging.create_pack().map_err(boxed)?;
            destination.write_all(&bytes)?;
            crate::fsx::sync_file(&destination, crate::fsx::FsyncComponent::Pack)?;
            drop(destination);
            (staging, hash, index)
        };
        staging.stage_index(&index).map_err(boxed)?;
        failpoint("bundle.before-pack-install")?;
        check_cancel(cancellation)?;
        if header.filter.is_some() {
            configure()?;
        }
        staging
            .install_with(hash, header.filter.is_some(), || Ok(()))
            .map_err(boxed)?;
        Ok(header)
    }

    /// A prerequisite can have more history than the buffered decoder can
    /// hold. For standalone increments accept only links and external bases
    /// proven by the advertised snapshots themselves. Authenticate those
    /// snapshots and every received record before the regular install step.
    fn stage_incremental(
        &self,
        header: &BundleHeader,
        file: File,
        staging: &Quarantine<'_>,
    ) -> Result<(Oid, Vec<u8>), Error> {
        use crate::store::{
            odb::ObjectDatabase,
            pack::{index_received, transfer::LocalPack},
        };
        let hash = header.hash;
        let db = self.inner.local_object_database()?;
        let mut reader = ReadSession::new(&db);
        let boundary = closure(
            hash,
            &mut reader,
            header.prerequisites.iter().map(|id| id.oid()).collect(),
            &mut WalkChecks {
                boundary_only: true,
                ..Default::default()
            },
        )?;
        for (&id, &kind) in &boundary {
            if kind == ObjectKind::Blob {
                reader.checkout_blob(id, &mut std::io::sink())?;
            }
        }
        drop(reader);
        let mut output = staging.create_pack().map_err(boxed)?;
        let len = std::io::copy(&mut file.take(MAX_PACK + 1), &mut output)?;
        crate::fsx::sync_file(&output, crate::fsx::FsyncComponent::Pack)?;
        drop(output);
        verify_pack_envelope(&mut staging.open_pack().map_err(boxed)?, hash)?;
        let anchor = staging.anchor().map_err(boxed)?;
        let indexed = index_received(
            staging.open_pack().map_err(boxed)?,
            hash,
            Some((&anchor, &db)),
            || Ok(()),
        )?;
        let local = LocalPack::open(
            staging.open_pack().map_err(boxed)?,
            indexed.index.clone(),
            hash,
        )?;
        let mut provided = boundary;
        let end = len - hash.byte_len() as u64;
        for record in local.records() {
            let row = record?;
            // index_received appends borrowed bases after the received
            // records. Never let an unrelated local object serve as one.
            if row.offset >= end && provided.get(&row.id) != Some(&row.kind) {
                return Err(store_corrupt("Bundle delta base outside prerequisites"));
            }
            if provided
                .insert(row.id, row.kind)
                .is_some_and(|kind| kind != row.kind)
            {
                return Err(store_corrupt("Bundle object link type mismatch"));
            }
        }
        drop(local);
        for head in &header.heads {
            let kind = provided
                .get(&head.id.oid())
                .ok_or(Error::MissingObject(head.id))?;
            if (head.name == b"HEAD" || head.name.starts_with(b"refs/heads/"))
                && *kind != ObjectKind::Commit
            {
                return Err(store_corrupt("Bundle branch does not name a commit"));
            }
        }
        // Check each edge while its source is inflated. No adjacency lists
        // or reconstructed blobs survive the visitor.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let edges = AtomicUsize::new(0);
        let verified = ReadSession::<&ObjectDatabase>::inspect_indexed_pack(
            &anchor,
            hash,
            indexed.index,
            |id, object| -> Result<(), Error> {
                if provided.get(&id) != Some(&object.kind) {
                    return Err(store_corrupt("Bundle object link type mismatch"));
                }
                let links = links(hash, object).map_err(boxed)?;
                let prior = edges.fetch_add(links.len(), Ordering::Relaxed);
                if prior.saturating_add(links.len()) > MAX_STREAMED_LINKS {
                    return Err(store_corrupt("Bundle exceeds link limit"));
                }
                for (target, expected) in links {
                    if provided.get(&target) != Some(&expected) {
                        return Err(store_corrupt(
                            "Bundle references missing or mistyped objects",
                        ));
                    }
                }
                Ok(())
            },
        )?;
        Ok(verified.into_index()?)
    }

    fn decode_bundle(
        &self,
        header: &BundleHeader,
        mut file: File,
        cancellation: Option<&Cancellation>,
    ) -> Result<(IndexedPack, Vec<u8>), Error> {
        let hash = self.object_hash();
        if header.hash != hash {
            return Err(Error::UnsupportedCapability(
                "bundle object format differs from repository",
            ));
        }
        if file
            .metadata()?
            .len()
            .saturating_sub(file.stream_position()?)
            > MAX_PACK
        {
            return Err(store_corrupt("Bundle pack size exceeds limit"));
        }
        let db = self.inner.local_object_database()?;
        let mut reader = ReadSession::new(&db);
        let mut checks = WalkChecks {
            filter: header.filter.as_ref(),
            cancellation,
            ..WalkChecks::default()
        };
        let prerequisites = closure(
            hash,
            &mut reader,
            header.prerequisites.iter().map(|id| id.oid()).collect(),
            &mut checks,
        )?;
        // Bound and snapshot the bundle payload before validating its links.
        let mut input = Vec::new();
        let mut file = file.take(MAX_PACK + 1);
        let mut chunk = vec![0; 64 * 1024];
        loop {
            check_cancel(cancellation)?;
            let count = file.read(&mut chunk)?;
            if count == 0 {
                break;
            }
            input.extend_from_slice(&chunk[..count]);
        }
        let len = input.len() as u64;
        if len > MAX_PACK {
            return Err(store_corrupt("Bundle pack size exceeds limit"));
        }
        let indexed = index_pack_from(
            Cursor::new(input.as_slice()),
            len,
            hash,
            || {
                if cancellation.is_some_and(Cancellation::is_cancelled) {
                    return Err(std::io::Error::other("Git transport cancelled"));
                }
                Ok(())
            },
            |id| prerequisites.get(&id).map(|_| reader.read(id)).transpose(),
        )?;
        let kind = |id: Oid| {
            indexed
                .objects
                .get(&id)
                .map(|object| object.kind)
                .or_else(|| prerequisites.get(&id).copied())
        };
        for (&id, &expected) in &checks.omitted {
            check_cancel(cancellation)?;
            if kind(id).is_some_and(|actual| actual != expected) {
                return Err(store_corrupt("Bundle object link type mismatch"));
            }
        }
        let mut edge_count = 0usize;
        for object in indexed.objects.values() {
            check_cancel(cancellation)?;
            let edges = links(hash, object).map_err(boxed)?;
            edge_count = edge_count.saturating_add(edges.len());
            if edge_count > MAX_LINKS {
                return Err(Error::GraphLimit {
                    resource: "bundle payload links",
                    limit: MAX_LINKS,
                });
            }
            for (target, expected) in edges {
                match kind(target) {
                    Some(actual) if actual == expected => {}
                    None if checks.may_omit(expected) => checks.omit(target, expected)?,
                    _ => {
                        return Err(store_corrupt(
                            "Bundle references missing or mistyped objects",
                        ));
                    }
                }
            }
        }
        for head in &header.heads {
            let kind = kind(head.id.oid()).ok_or(Error::MissingObject(head.id))?;
            if (head.name == b"HEAD" || head.name.starts_with(b"refs/heads/"))
                && kind != ObjectKind::Commit
            {
                return Err(store_corrupt("Bundle branch does not name a commit"));
            }
        }
        Ok((indexed, input))
    }
}

// Retry capacity failures only. A malformed pack, cancellation or missing
// prerequisite must never be reinterpreted as permission to skip validation.
fn streamable_limit(error: &Error) -> bool {
    match error {
        Error::GraphLimit {
            resource: "bundle prerequisite graph" | "bundle payload links",
            ..
        } => true,
        Error::Store(error) => matches!(
            error.as_ref(),
            crate::store::Error::Limit(
                "inflated pack size" | "inflated delta size" | "external pack delta bases"
            )
        ),
        _ => false,
    }
}

fn verify_pack_envelope(file: &mut File, hash: HashKind) -> Result<(), Error> {
    let width = hash.byte_len();
    let len = file
        .metadata()?
        .len()
        .saturating_sub(file.stream_position()?);
    let body = len
        .checked_sub(width as u64 + rgit_kernel::pack::HEADER_LEN)
        .filter(|_| len <= MAX_PACK)
        .ok_or_else(|| store_corrupt("Invalid bundle pack length"))?;
    let mut prefix = [0; 12];
    file.read_exact(&mut prefix)?;
    let count = u32::from_be_bytes([prefix[8], prefix[9], prefix[10], prefix[11]]);
    if !prefix.starts_with(HEADER)
        || count as usize > MAX_OBJECTS
        || u64::from(count) > body / 9
        || (body == 0) != (count == 0)
    {
        return Err(store_corrupt("Invalid bundle pack header"));
    }
    let digest = checksum(hash, prefix.as_slice().chain(Read::by_ref(file).take(body)))?;
    let mut trailer = [0; 32];
    file.read_exact(&mut trailer[..width])?;
    if digest.as_bytes() != &trailer[..width] || file.read(&mut trailer[..1])? != 0 {
        return Err(store_corrupt("Bundle pack checksum mismatch"));
    }
    Ok(())
}

fn default_head(revision: &[u8]) -> &[u8] {
    if revision.is_empty() {
        b"HEAD"
    } else {
        revision
    }
}

#[derive(Debug)]
pub enum CapabilityError {
    Unknown(Vec<u8>),
    Hash(Vec<u8>),
}

impl std::fmt::Display for CapabilityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown(value) => {
                write!(f, "unknown capability '{}'", String::from_utf8_lossy(value))
            }
            Self::Hash(value) => write!(
                f,
                "unrecognized bundle hash algorithm: {}",
                String::from_utf8_lossy(value)
            ),
        }
    }
}

impl std::error::Error for CapabilityError {}

fn parse_header(reader: &mut impl BufRead) -> Result<BundleHeader, Error> {
    let malformed = || store_corrupt("Malformed bundle header");
    let mut line = Vec::new();
    read_line(reader, &mut line)?;
    let v3 = match line.as_slice() {
        b"# v2 git bundle\n" => false,
        b"# v3 git bundle\n" => true,
        _ => return Err(malformed()),
    };
    let mut hash = HashKind::Sha1;
    let mut explicit_hash = false;
    let mut filter = None;
    let mut prerequisites = Vec::new();
    let mut seen_prerequisites = BTreeSet::new();
    let mut heads = Vec::new();
    let mut names = BTreeSet::new();
    loop {
        read_line(reader, &mut line)?;
        let row = &line[..line.len() - 1];
        if row.is_empty() {
            break;
        }
        if let Some(capability) = row.strip_prefix(b"@") {
            if !v3 || !heads.is_empty() || !prerequisites.is_empty() {
                return Err(malformed());
            }
            let separator = capability
                .iter()
                .copied()
                .position(capability_delimiter)
                .ok_or_else(|| {
                    Error::Other(Box::new(CapabilityError::Unknown(capability.to_vec())))
                })?;
            let (key, value) = (&capability[..separator], &capability[separator + 1..]);
            if key.is_empty()
                || value.is_empty()
                || !key.iter().copied().all(capability_key_byte)
                || !value.iter().copied().all(capability_value_byte)
            {
                return Err(malformed());
            }
            match key {
                b"filter" if filter.is_none() => {
                    filter = Some(Filter::parse_simple(value).map_err(boxed)?)
                }
                b"object-format" if !explicit_hash => {
                    hash = match value {
                        b"sha1" => HashKind::Sha1,
                        b"sha256" => HashKind::Sha256,
                        _ => {
                            return Err(Error::Other(Box::new(CapabilityError::Hash(
                                value.to_vec(),
                            ))));
                        }
                    };
                    explicit_hash = true;
                }
                b"filter" | b"object-format" => return Err(malformed()),
                _ => {
                    return Err(Error::Other(Box::new(CapabilityError::Unknown(
                        capability.to_vec(),
                    ))));
                }
            }
            continue;
        }
        let prerequisite = row.starts_with(b"-");
        let row = row.strip_prefix(b"-").unwrap_or(row);
        let split = hash.byte_len() * 2;
        if row.get(split) != Some(&b' ') {
            return Err(malformed());
        }
        let id = ObjectId::from_hex(&row[..split])?;
        if id.is_null() {
            return Err(malformed());
        }
        let name = &row[split + 1..];
        if prerequisite {
            if !heads.is_empty() || !seen_prerequisites.insert(id) {
                return Err(malformed());
            }
            prerequisites.push(id);
        } else {
            if (name != b"HEAD" && validate_refname(name).is_err()) || !names.insert(name.to_vec())
            {
                return Err(malformed());
            }
            heads.push(Reference {
                name: name.to_vec(),
                id,
            });
        }
    }
    if heads.is_empty() {
        return Err(malformed());
    }
    Ok(BundleHeader {
        hash,
        filter,
        prerequisites,
        heads,
    })
}

fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Result<(), Error> {
    line.clear();
    reader.take(65_537).read_until(b'\n', line)?;
    if line.len() > 65_536 || line.last() != Some(&b'\n') || line.contains(&0) {
        return Err(store_corrupt("Invalid or truncated bundle header line"));
    }
    Ok(())
}

fn check_cancel(cancellation: Option<&Cancellation>) -> Result<(), Error> {
    if cancellation.is_some_and(Cancellation::is_cancelled) {
        return Err(boxed(crate::transport::Error::Cancelled));
    }
    Ok(())
}

#[derive(Default)]
struct WalkChecks<'a> {
    filter: Option<&'a Filter>,
    omit_present: bool,
    // A positive range can use only the advertised snapshots. When using
    // these for installation, stage_incremental also authenticates blobs.
    boundary_only: bool,
    cancellation: Option<&'a Cancellation>,
    omitted: BTreeMap<Oid, ObjectKind>,
}

impl WalkChecks<'_> {
    fn may_omit(&self, kind: ObjectKind) -> bool {
        self.filter
            .as_ref()
            .is_some_and(|filter| filter.may_omit(kind))
    }

    fn omit(&mut self, id: Oid, kind: ObjectKind) -> Result<(), Error> {
        if self
            .omitted
            .insert(id, kind)
            .is_some_and(|earlier| earlier != kind)
        {
            return Err(store_corrupt(
                "Conflicting types for an omitted bundle object",
            ));
        }
        Ok(())
    }
}

fn closure(
    hash: HashKind,
    reader: &mut ReadSession<impl std::borrow::Borrow<crate::store::odb::ObjectDatabase>>,
    roots: Vec<Oid>,
    checks: &mut WalkChecks<'_>,
) -> Result<BTreeMap<Oid, ObjectKind>, Error> {
    let pending = roots
        .into_iter()
        .map(|id| (id, Some(ObjectKind::Commit)))
        .collect();
    let mut closure = BTreeMap::new();
    walk(
        hash,
        reader,
        pending,
        &mut closure,
        |_, _| Ok(()),
        &BTreeMap::new(),
        checks,
    )?;
    Ok(closure)
}

fn walk(
    hash: HashKind,
    reader: &mut ReadSession<impl std::borrow::Borrow<crate::store::odb::ObjectDatabase>>,
    mut pending: Vec<(Oid, Option<ObjectKind>)>,
    seen: &mut BTreeMap<Oid, ObjectKind>,
    mut visit: impl FnMut(Oid, &Object) -> Result<(), Error>,
    exclude: &BTreeMap<Oid, ObjectKind>,
    checks: &mut WalkChecks<'_>,
) -> Result<(), Error> {
    let mut count = 0usize;
    let mut bytes = 0u64;
    while let Some((id, expected)) = pending.pop() {
        check_cancel(checks.cancellation)?;
        if let Some(&kind) = exclude
            .get(&id)
            .or_else(|| seen.get(&id))
            .or_else(|| expected.and_then(|_| checks.omitted.get(&id)))
        {
            if expected.is_some_and(|expected| expected != kind) {
                return Err(store_corrupt("Bundle object link type mismatch"));
            }
            continue;
        }
        if checks.boundary_only && expected == Some(ObjectKind::Blob) {
            // A validated tree already carries the blob id. Never inflate
            // unchanged file contents simply to exclude them from the pack.
            seen.insert(id, ObjectKind::Blob);
            continue;
        }
        let object = match (reader.read(id), expected) {
            (Err(crate::store::Error::MissingObject(missing)), Some(kind))
                if missing == id && checks.may_omit(kind) =>
            {
                checks.omit(id, kind)?;
                continue;
            }
            (result, _) => result?,
        };
        if expected.is_some_and(|expected| expected != object.kind) {
            return Err(store_corrupt("Bundle object link type mismatch"));
        }
        if expected.is_some()
            && checks.omit_present
            && checks
                .filter
                .is_some_and(|filter| filter.omits(object.kind, object.data.len()))
        {
            checks.omit(id, object.kind)?;
            continue;
        }
        let edges = links(hash, &object).map_err(boxed)?;
        count += edges.len();
        bytes = bytes.saturating_add(object.data.len() as u64);
        if count > MAX_LINKS || seen.len() >= MAX_OBJECTS || bytes > MAX_PACK {
            if !checks.boundary_only && !checks.omit_present {
                return Err(Error::GraphLimit {
                    resource: "bundle prerequisite graph",
                    limit: if count > MAX_LINKS {
                        MAX_LINKS
                    } else if seen.len() >= MAX_OBJECTS {
                        MAX_OBJECTS
                    } else {
                        MAX_PACK as usize
                    },
                });
            }
            return Err(store_corrupt("Bundle graph exceeds resource limits"));
        }
        seen.insert(id, object.kind);
        visit(id, &object)?;
        pending.extend(
            edges
                .into_iter()
                .filter(|(_, kind)| !checks.boundary_only || *kind != ObjectKind::Commit)
                .map(|(id, kind)| (id, Some(kind))),
        );
    }
    Ok(())
}

struct Pack(PackWriter<Vec<u8>>);

impl Pack {
    fn new() -> Self {
        let mut bytes = HEADER.to_vec();
        bytes.extend_from_slice(&[0; 4]);
        Self(PackWriter::new(bytes, MAX_PACK - 32))
    }

    fn add(&mut self, id: Oid, object: &Object) -> Result<(), Error> {
        self.0.add(
            id,
            Object {
                kind: object.kind,
                data: object.data.clone(),
            },
        )
    }

    fn finish(self, hash: HashKind) -> Result<(Vec<u8>, Oid, Vec<u8>), Error> {
        let (mut bytes, _, entries) = self.0.finish()?;
        bytes[8..12].copy_from_slice(&(entries.len() as u32).to_be_bytes());
        let id = checksum(hash, bytes.as_slice())?;
        bytes.extend_from_slice(id.as_bytes());
        let index = encode_index(id, &entries)?;
        Ok((bytes, id, index))
    }
}

fn boxed(error: crate::transport::Error) -> Error {
    Error::Other(Box::new(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_payload_limits_use_quarantine_but_corruption_does_not() {
        for resource in [
            "inflated pack size",
            "inflated delta size",
            "external pack delta bases",
        ] {
            assert!(streamable_limit(
                &crate::store::Error::Limit(resource).into()
            ));
        }
        assert!(streamable_limit(&Error::GraphLimit {
            resource: "bundle payload links",
            limit: MAX_LINKS
        }));
        assert!(!streamable_limit(
            &crate::store::Error::Malformed("pack object size").into()
        ));
        assert!(!streamable_limit(
            &crate::store::Error::Limit("compressed pack entry size").into()
        ));
    }

    #[test]
    fn streamed_incremental_accepts_only_declared_bases_and_links() -> Result<(), Error> {
        use crate::write::{CommitRequest, InitOptions, Signature};
        let root = tempfile::tempdir()?;
        let repo = crate::write::init(root.path(), &InitOptions::default())?;
        let hash = repo.object_hash();
        let objects = repo.common_anchor()?.sub(b"objects")?;
        let data: Vec<u8> = (0u32..4096).flat_map(u32::to_le_bytes).collect();
        let base = repo.write_blob(&data)?;
        let other = repo.write_blob(b"unrelated")?;
        let who = Signature {
            name: b"A".to_vec(),
            email: b"a@a".to_vec(),
            seconds: 1700000000,
            offset_minutes: 0,
        };
        let mut changed = data.clone();
        changed.push(b'x');
        let target = crate::write::hash_object(hash, crate::ObjectKind::Blob, &changed)?;
        for included in [true, false] {
            let id = if included { base } else { other };
            let tree = repo.mktree(format!("100644 blob {id}\tf\n").as_bytes(), false, false)?;
            let parent = repo.commit_tree(
                tree,
                &[],
                &CommitRequest {
                    message: b"base\n".to_vec(),
                    author: who.clone(),
                    committer: who.clone(),
                    allow_empty: true,
                },
            )?;
            for delta in [true, false] {
                let mut pack = Pack::new();
                let head = if delta {
                    pack.0 = pack.0.with_thin_bases(
                        [(
                            base.oid(),
                            Object {
                                kind: ObjectKind::Blob,
                                data: data.clone(),
                            },
                        )],
                        false,
                    );
                    pack.0.add(
                        target.oid(),
                        Object {
                            kind: ObjectKind::Blob,
                            data: changed.clone(),
                        },
                    )?;
                    target
                } else {
                    let bytes = [b"100644 file\0".as_slice(), base.as_slice()].concat();
                    let tree = crate::write::hash_object(hash, crate::ObjectKind::Tree, &bytes)?;
                    pack.0.add(
                        tree.oid(),
                        Object {
                            kind: ObjectKind::Tree,
                            data: bytes,
                        },
                    )?;
                    tree
                };
                let (bytes, _, _) = pack.finish(hash)?;
                if delta {
                    assert_eq!((bytes[12] >> 4) & 7, 7);
                }
                let mut file = tempfile::tempfile()?;
                file.write_all(&bytes)?;
                file.rewind()?;
                let header = BundleHeader {
                    prerequisites: vec![parent],
                    heads: vec![Reference {
                        name: b"refs/tags/t".to_vec(),
                        id: head,
                    }],
                    hash,
                    filter: None,
                };
                let stage = Quarantine::new(&objects).map_err(boxed)?;
                let result = repo.stage_incremental(&header, file, &stage);
                if included {
                    result?;
                } else {
                    let message = if delta {
                        "outside prerequisites"
                    } else {
                        "missing or mistyped"
                    };
                    assert!(result.is_err_and(|err| err.to_string().contains(message)));
                }
            }
        }
        assert_eq!(
            std::fs::read_dir(repo.git_dir().join("objects/pack"))?.count(),
            0
        );
        Ok(())
    }

    #[test]
    fn incompatible_omitted_links_are_rejected_before_bundle_installation() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let repo = crate::write::init(dir.path(), &crate::write::InitOptions::default())?;
        let absent = [17; 20];
        let bytes = [
            b"40000 dir\0".as_slice(),
            &absent,
            b"100644 leaf\0",
            &absent,
        ]
        .concat();
        let hash = HashKind::Sha1;
        let tree = crate::write::hash_object(hash, crate::ObjectKind::Tree, &bytes)?.oid();
        let mut pack = Pack::new();
        pack.0.add(
            tree,
            Object {
                kind: ObjectKind::Tree,
                data: bytes,
            },
        )?;
        let (pack, _, _) = pack.finish(hash)?;
        let mut file = tempfile::tempfile()?;
        write!(
            file,
            "# v3 git bundle\n@filter=tree:0\n{} refs/tags/tree\n\n",
            ObjectId::from(tree)
        )?;
        file.write_all(&pack)?;
        file.rewind()?;
        let result = repo.unbundle_transport(file, Some(Filter::TreeZero), None, || {
            panic!("the bundle passed verification with conflicting link types");
        });
        assert!(result.is_err_and(|error| error.to_string().contains("Conflicting types")));
        Ok(())
    }

    #[test]
    fn cancelled_bundle_leaves_the_pack_directory_empty() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let repo = crate::write::init(dir.path(), &crate::write::InitOptions::default())?;
        let hash = HashKind::Sha1;
        let blob = crate::write::hash_object(hash, crate::ObjectKind::Blob, b"test")?.oid();
        let mut pack = Pack::new();
        pack.0.add(
            blob,
            Object {
                kind: ObjectKind::Blob,
                data: b"test".to_vec(),
            },
        )?;
        let (pack, _, _) = pack.finish(hash)?;
        let mut file = tempfile::tempfile()?;
        write!(
            file,
            "# v3 git bundle\n@filter=blob:none\n{} refs/tags/blob\n\n",
            ObjectId::from(blob)
        )?;
        file.write_all(&pack)?;
        file.rewind()?;
        let cancellation = Cancellation::default();
        cancellation.cancel();
        let result =
            repo.unbundle_transport(file, Some(Filter::BlobNone), Some(&cancellation), || {
                panic!("a cancelled bundle reached publication");
            });
        assert!(result.is_err_and(|error| error.to_string().contains("cancelled")));
        assert_eq!(
            std::fs::read_dir(repo.git_dir().join("objects/pack"))?.count(),
            0
        );
        Ok(())
    }

    #[test]
    fn bundle_pack_indexing_scales_in_record_passes_and_source_bytes() -> Result<(), Error> {
        use std::{cell::Cell, io};

        struct Counted<'a> {
            input: Cursor<Vec<u8>>,
            bytes: &'a Cell<usize>,
        }

        impl Read for Counted<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                let count = self.input.read(buffer)?;
                self.bytes.set(self.bytes.get() + count);
                Ok(count)
            }
        }

        impl Seek for Counted<'_> {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                self.input.seek(position)
            }
        }

        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let mut previous = None;
            for count in [10, 100, 1_000] {
                let mut pack = Pack::new();
                for n in 0..count {
                    let data = format!("bundle blob {n:04}\n").into_bytes();
                    let object = Object {
                        kind: ObjectKind::Blob,
                        data,
                    };
                    let framed = format!("blob {}\0", object.data.len());
                    let id = checksum(hash, framed.as_bytes().chain(object.data.as_slice()))?;
                    pack.add(id, &object)?;
                }
                let (input, id, expected_index) = pack.finish(hash)?;
                let length = input.len();
                let bytes = Cell::new(0);
                let mut operations = 0;
                let indexed = index_pack_from(
                    Counted {
                        input: Cursor::new(input),
                        bytes: &bytes,
                    },
                    length as u64,
                    hash,
                    || {
                        operations += 1;
                        Ok(())
                    },
                    |_| Err(crate::store::Error::Malformed("unexpected external delta")),
                )?;
                assert_eq!(indexed.hash, id);
                assert_eq!(indexed.objects.len(), count);
                assert_eq!(indexed.index, expected_index);
                let bytes = bytes.get();
                eprintln!("{hash:?} {count}: {operations} record visits, {bytes} bytes read");
                assert_eq!(operations, count * 2);
                if let Some(previous) = previous {
                    assert!(
                        bytes <= previous * 20,
                        "{hash:?} {count}: {previous} -> {bytes} bytes"
                    );
                }
                previous = Some(bytes);
            }
        }
        Ok(())
    }

    #[test]
    fn header_version_capability_and_oid_width_matrix() {
        for version in [
            b"# v2 git bundle\n".as_slice(),
            b"# v3 git bundle\n",
            b"# v4 git bundle\n",
        ] {
            for capability in [
                b"".as_slice(),
                b"@object-format=sha1\n",
                b"@object-format=sha256\n",
                b"@filter=blob:none\n",
            ] {
                for width in [39, 40, 41, 63, 64, 65] {
                    let oid = vec![b'f'; width];
                    let header = [version, capability, &oid, b" refs/heads/main\n\n"].concat();
                    let accepted = (version[3] == b'2' && capability.is_empty() && width == 40)
                        || (version[3] == b'3'
                            && ((capability.is_empty()
                                || capability == b"@object-format=sha1\n"
                                || capability == b"@filter=blob:none\n")
                                && width == 40
                                || capability == b"@object-format=sha256\n" && width == 64));
                    assert_eq!(
                        parse_header(&mut header.as_slice()).is_ok(),
                        accepted,
                        "{header:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn bundle_header_rejects_truncations_and_malformed_ref_records() {
        let signature = b"# v2 git bundle\n";
        let oid = [b'1'; 40];
        let valid = [signature.as_slice(), &oid, b" refs/heads/main\n\n"].concat();
        for length in 0..valid.len() {
            assert!(
                parse_header(&mut &valid[..length]).is_err(),
                "prefix length {length}"
            );
        }
        for name in [
            b"refs/heads/main.lock".as_slice(),
            b"refs/heads/../outside",
            b"refs/heads/\0name",
            b"refs/heads/a b",
        ] {
            let header = [signature.as_slice(), &oid, b" ", name, b"\n\n"].concat();
            assert!(parse_header(&mut header.as_slice()).is_err(), "{name:?}");
        }
    }
}
