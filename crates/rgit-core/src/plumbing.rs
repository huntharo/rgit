//! Object plumbing for scripts and interchange commands.

use std::collections::BTreeSet;

use bstr::ByteSlice;
use rgit_kernel::tree::{self, TreeEntry, TreeMode};

use crate::{
    BStr, Error, ObjectId, ObjectKind, Reference, Repository,
    inspection::{
        InspectionObjects, decode_tree, encode_tree, object_link, store_corrupt, tree_mode,
    },
    log_show::Commit,
    store::{self, HashKind},
};

/// Single-pass exact full-length hex OID parser (accepts ASCII upper/lower hex,
/// rejects null OIDs). Avoids intermediate lowercasing allocations in batch loops.
pub fn parse_exact_oid(hash: HashKind, hex: &[u8]) -> Option<ObjectId> {
    const HEX: [u8; 256] = {
        let mut table = [0xffu8; 256];
        let mut i = b'0';
        while i <= b'9' {
            table[i as usize] = i - b'0';
            i += 1;
        }
        let mut i = b'a';
        while i <= b'f' {
            table[i as usize] = i - b'a' + 10;
            i += 1;
        }
        let mut i = b'A';
        while i <= b'F' {
            table[i as usize] = i - b'A' + 10;
            i += 1;
        }
        table
    };
    let width = hash.byte_len();
    if hex.len() != width * 2 {
        return None;
    }
    let mut raw = [0u8; 32];
    let mut nonzero = 0u8;
    let mut i = 0usize;
    while i < width {
        let hi = HEX[hex[i * 2] as usize];
        let lo = HEX[hex[i * 2 + 1] as usize];
        if (hi | lo) & 0xf0 != 0 {
            return None;
        }
        let byte = (hi << 4) | lo;
        raw[i] = byte;
        nonzero |= byte;
        i += 1;
    }
    if nonzero == 0 {
        return None;
    }
    match hash {
        HashKind::Sha1 => {
            let mut out = [0u8; 20];
            out.copy_from_slice(&raw[..20]);
            Some(ObjectId::Sha1(out))
        }
        HashKind::Sha256 => Some(ObjectId::Sha256(raw)),
    }
}

pub fn parse_kind(kind: &[u8]) -> Result<ObjectKind, Error> {
    match kind {
        b"blob" => Ok(ObjectKind::Blob),
        b"tree" => Ok(ObjectKind::Tree),
        b"commit" => Ok(ObjectKind::Commit),
        b"tag" => Ok(ObjectKind::Tag),
        _ => Err(Error::UnsupportedCapability("unknown object type")),
    }
}

pub fn hash_input(
    repo: Option<&Repository>,
    kind: ObjectKind,
    data: &[u8],
    write: bool,
) -> Result<ObjectId, Error> {
    let hash = repo.map_or(HashKind::Sha1, Repository::object_hash);
    match kind {
        ObjectKind::Blob => {}
        ObjectKind::Tree => {
            decode_tree(data, hash)?;
        }
        ObjectKind::Commit => {
            Commit::parse(data, hash)?;
        }
        ObjectKind::Tag => {
            object_link(data, b"object ", hash)?;
            let _ = parse_kind(
                data.lines()
                    .nth(1)
                    .and_then(|line| line.strip_prefix(b"type "))
                    .ok_or_else(|| store_corrupt("Missing tag target type"))?,
            )?;
            if !data
                .lines()
                .nth(2)
                .is_some_and(|line| line.starts_with(b"tag "))
            {
                return Err(store_corrupt("Missing tag name"));
            }
        }
    }
    if write {
        repo.ok_or(Error::UnsupportedCapability(
            "object writes require a repository",
        ))?
        .write_loose_object(kind, data)
    } else {
        crate::write::hash_object(hash, kind, data)
    }
}

/// Validate the identity and date fields used by an annotated tag.
fn check_tagger(value: &[u8]) -> Result<(), Error> {
    let invalid = || store_corrupt("Malformed tagger");
    let (name, rest) = split_once(value, b'<').ok_or_else(invalid)?;
    let (email, date) = split_once(rest, b'>').ok_or_else(invalid)?;
    let (seconds, zone) =
        split_once(date.strip_prefix(b" ").ok_or_else(invalid)?, b' ').ok_or_else(invalid)?;
    if !name.ends_with(b" ")
        || name.contains(&b'>')
        || email.contains(&b'<')
        || seconds.is_empty()
        || !seconds.iter().all(u8::is_ascii_digit)
        || (seconds.len() > 1 && seconds[0] == b'0')
        || std::str::from_utf8(seconds)
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .is_none()
        || zone.len() != 5
        || !matches!(zone[0], b'+' | b'-')
        || !zone[1..].iter().all(u8::is_ascii_digit)
    {
        return Err(invalid());
    }
    Ok(())
}

pub struct ObjectReader<'a> {
    repo: &'a Repository,
    objects: InspectionObjects,
}

pub struct Object {
    pub id: ObjectId,
    pub kind: ObjectKind,
    pub data: Vec<u8>,
}

impl<'a> ObjectReader<'a> {
    pub fn new(repo: &'a Repository) -> Result<Self, Error> {
        Ok(Self {
            repo,
            objects: InspectionObjects::new(repo, &repo.common_anchor()?)?,
        })
    }

    pub fn expect_long_walk(&mut self) {
        self.objects.expect_long_walk();
    }

    pub fn batch_info_exact(
        &mut self,
        ids: &[ObjectId],
    ) -> Result<Vec<Option<crate::ObjectInfo>>, Error> {
        let headers = self.objects.batch_headers_optional(ids)?;
        Ok(headers
            .into_iter()
            .map(|opt| opt.map(|(kind, size)| crate::ObjectInfo { kind, size }))
            .collect())
    }

    pub fn batch_stream_exact<E: From<Error>>(
        &mut self,
        ids: &[ObjectId],
        mut visit: impl FnMut(usize, Option<Object>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.objects.batch_read_exact(ids, |idx, id, obj| {
            visit(idx, obj.map(|(kind, data)| Object { id, kind, data }))
        })
    }

    /// Batch already-known full object names. Revision expressions can be
    /// resolved individually without driving a second graph walk here.
    pub fn prefetch_exact<'b>(
        &mut self,
        names: impl IntoIterator<Item = &'b [u8]>,
    ) -> Result<(), Error> {
        if !crate::transport::promisor::configured(&self.repo.inner) {
            return Ok(());
        }
        let hash = self.repo.object_hash();
        self.objects.prefetch(
            names
                .into_iter()
                .filter_map(|name| parse_exact_oid(hash, name)),
        )
    }

    pub fn get(&mut self, revision: &BStr) -> Result<Option<Object>, Error> {
        self.lookup(revision, Self::by_id)
    }

    pub fn info(
        &mut self,
        revision: &BStr,
    ) -> Result<Option<(ObjectId, crate::ObjectInfo)>, Error> {
        self.lookup(revision, |reader, id| Ok((id, reader.info_by_id(id)?)))
    }

    pub fn info_by_id(&mut self, id: ObjectId) -> Result<crate::ObjectInfo, Error> {
        let (kind, size) = self.objects.header(id)?;
        Ok(crate::ObjectInfo { kind, size })
    }

    // The operation below checks existence itself. Ordinary resolution
    // would first inflate and hash the exact same object in a new session.
    pub(crate) fn resolve_for_read(&self, revision: &BStr) -> Result<ObjectId, Error> {
        if revision.len() == self.repo.object_hash().byte_len() * 2
            && revision.iter().all(u8::is_ascii_hexdigit)
        {
            return ObjectId::from_hex(revision);
        }
        if !revision.iter().any(|b| matches!(b, b'^' | b'~' | b':')) {
            let refs = self.repo.inner.open_ref_view()?;
            if let Some(oid) = self.repo.inner.resolve_name_only(revision, &refs)? {
                return Ok(oid.into());
            }
        }
        self.repo.resolve(revision)
    }

    fn lookup<T>(
        &mut self,
        revision: &BStr,
        read: impl FnOnce(&mut Self, ObjectId) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        let id = match self.resolve_for_read(revision) {
            Ok(id) => id,
            Err(Error::MissingObject(_)) => return Ok(None),
            Err(Error::Store(error))
                if matches!(
                    error.as_ref(),
                    store::Error::MissingRef(_)
                        | store::Error::InvalidRef(_)
                        | store::Error::Malformed("Path is absent from the tree")
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        match read(self, id) {
            Ok(object) => Ok(Some(object)),
            Err(Error::MissingObject(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Bytes the stored object occupies: a loose file's length or a packed
    /// record's length. `None` when the object is absent.
    pub fn disk_size(&mut self, id: ObjectId) -> Result<Option<u64>, Error> {
        self.objects.disk_size(id)
    }

    pub fn by_id(&mut self, id: ObjectId) -> Result<Object, Error> {
        let (kind, data) = self.objects.read(id)?;
        Ok(Object { id, kind, data })
    }
}

pub struct TreeRow<'a> {
    pub mode: u32,
    pub kind: ObjectKind,
    pub id: ObjectId,
    pub name: &'a [u8],
}

impl Object {
    pub fn tree_rows(&self) -> Result<Vec<TreeRow<'_>>, Error> {
        decode_tree(&self.data, self.id.kind()).map(|entries| {
            entries
                .into_iter()
                .map(|entry| {
                    let mode = match entry.mode {
                        TreeMode::Tree => 0o40000,
                        TreeMode::File => 0o100644,
                        TreeMode::Executable => 0o100755,
                        TreeMode::Symlink => 0o120000,
                        TreeMode::Gitlink => 0o160000,
                    };
                    TreeRow {
                        mode,
                        kind: mode_kind(entry.mode),
                        id: entry.oid.into(),
                        name: entry.name,
                    }
                })
                .collect()
        })
    }
}

fn mode_kind(mode: TreeMode) -> ObjectKind {
    match mode {
        TreeMode::Tree => ObjectKind::Tree,
        TreeMode::File | TreeMode::Executable | TreeMode::Symlink => ObjectKind::Blob,
        TreeMode::Gitlink => ObjectKind::Commit,
    }
}

pub(crate) fn split_once(bytes: &[u8], delimiter: u8) -> Option<(&[u8], &[u8])> {
    let index = bytes.iter().position(|&byte| byte == delimiter)?;
    Some((&bytes[..index], &bytes[index + 1..]))
}

/// Decode a C-style Git pathname, returning bytes following the closing quote.
pub fn quoted_path(mut input: &[u8]) -> Result<(Vec<u8>, &[u8]), Error> {
    let invalid = || store_corrupt("Malformed quoted path");
    input = input.strip_prefix(b"\"").ok_or_else(invalid)?;
    let mut out = Vec::new();
    while let Some((&byte, rest)) = input.split_first() {
        input = rest;
        match byte {
            b'"' => return Ok((out, input)),
            b'\\' => {
                let (&escape, rest) = input.split_first().ok_or_else(invalid)?;
                input = rest;
                out.push(match escape {
                    b'a' => 7,
                    b'b' => 8,
                    b't' => 9,
                    b'n' => 10,
                    b'v' => 11,
                    b'f' => 12,
                    b'r' => 13,
                    b'"' | b'\\' => escape,
                    b'0'..=b'3' => {
                        let [second @ b'0'..=b'7', third @ b'0'..=b'7', rest @ ..] = input else {
                            return Err(invalid());
                        };
                        input = rest;
                        (escape - b'0') * 64 + (*second - b'0') * 8 + (*third - b'0')
                    }
                    _ => return Err(invalid()),
                });
            }
            _ => out.push(byte),
        }
    }
    Err(invalid())
}

impl Repository {
    /// Discover a repository with either native reference backend.
    pub fn discover_scripting(directory: &std::path::Path) -> Result<Self, Error> {
        Ok(Self {
            inner: store::Repository::discover_transport(directory)?,
        })
    }

    /// Apply built-in check-in conversions when hash-object has a path.
    pub fn hash_object_input(&self, path: &[u8], data: Vec<u8>) -> Result<Vec<u8>, Error> {
        crate::inspection::validate_path(path)?;
        let mut cache = crate::store::attributes::AttributeCache::default();
        let (attrs, _) = cache.query(&self.inner, path, false, |_| Ok(None))?;
        let config = crate::conversion::Config::read(&self.inner)?;
        let conversion = crate::conversion::Conversion::new(config, &attrs)?;
        let filtered =
            crate::filter::clean(&self.inner, attrs.get(b"filter".as_slice()), path, &data)?;
        let decoded = conversion.encoding.decode(filtered.unwrap_or(data))?;
        Ok(conversion.clean(decoded, false, true)?.0)
    }

    /// Validate a complete annotated tag before publishing its original bytes.
    pub fn mktag(&self, data: &[u8], strict: bool) -> Result<(ObjectId, Vec<&'static str>), Error> {
        let invalid = || store_corrupt("Malformed tag header");
        let header = data.find(b"\n\n").map_or(data, |end| &data[..end]);
        if header.contains(&0) || (header.len() == data.len() && !data.ends_with(b"\n")) {
            return Err(invalid());
        }
        let mut lines = header.split(|&b| b == b'\n');
        let target = object_link(
            lines.next().ok_or_else(invalid)?,
            b"object ",
            self.object_hash(),
        )?;
        let expected = parse_kind(
            lines
                .next()
                .and_then(|l| l.strip_prefix(b"type "))
                .ok_or_else(invalid)?,
        )?;
        let name = lines
            .next()
            .and_then(|l| l.strip_prefix(b"tag "))
            .ok_or_else(invalid)?;
        let mut warnings = Vec::new();
        if rgit_kernel::refname::validate_refname(&[b"refs/tags/".as_slice(), name].concat())
            .is_err()
        {
            warnings.push("badTagName");
        }
        let mut rest = lines.peekable();
        if let Some(tagger) = rest.peek().and_then(|l| l.strip_prefix(b"tagger ")) {
            check_tagger(tagger)?;
            rest.next();
        } else {
            warnings.push("missingTaggerEntry");
        }
        if rest.any(|line| !line.is_empty()) {
            warnings.push("extraHeaderEntry");
        }
        if strict && let Some(reason) = warnings.first() {
            return Err(store_corrupt(reason));
        }
        let actual = ObjectReader::new(self)?.by_id(target)?.kind;
        if actual != expected {
            return Err(Error::UnexpectedKind { expected, actual });
        }
        Ok((self.write_loose_object(ObjectKind::Tag, data)?, warnings))
    }

    pub fn mktree(&self, input: &[u8], nul: bool, allow_missing: bool) -> Result<ObjectId, Error> {
        let invalid = || store_corrupt("Malformed mktree entry");
        let mut names = Vec::new();
        let mut values = Vec::new();
        let mut objects = ObjectReader::new(self)?;
        let separator = if nul { 0 } else { b'\n' };
        if nul && !input.is_empty() && !input.ends_with(&[0]) {
            return Err(invalid());
        }
        let input = input.strip_suffix(&[separator]).unwrap_or(input);
        for line in input
            .split(|&byte| byte == separator)
            .take(if input.is_empty() { 0 } else { usize::MAX })
        {
            let (header, path) = split_once(line, b'\t').ok_or_else(invalid)?;
            let (mode, rest) = split_once(header, b' ').ok_or_else(invalid)?;
            let (kind, hex) = split_once(rest, b' ').ok_or_else(invalid)?;
            let mode = tree_mode(
                u32::from_str_radix(std::str::from_utf8(mode).map_err(|_| invalid())?, 8)
                    .map_err(|_| invalid())?,
            )?;
            let kind = parse_kind(kind)?;
            if kind != mode_kind(mode) {
                return Err(Error::UnexpectedKind {
                    expected: mode_kind(mode),
                    actual: kind,
                });
            }
            let id = ObjectId::from_hex(hex)?;
            if id.kind() != self.object_hash() || id.is_null() {
                return Err(invalid());
            }
            match objects.by_id(id) {
                Ok(object) if object.kind != kind => {
                    return Err(Error::UnexpectedKind {
                        expected: kind,
                        actual: object.kind,
                    });
                }
                Ok(_) => {}
                Err(Error::MissingObject(_)) if allow_missing || mode == TreeMode::Gitlink => {}
                Err(error) => return Err(error),
            }
            let name = if !nul && path.starts_with(b"\"") {
                let (name, suffix) = quoted_path(path)?;
                if !suffix.is_empty() {
                    return Err(invalid());
                }
                name
            } else {
                path.to_vec()
            };
            crate::inspection::validate_path(&name)?;
            if name.contains(&b'/') {
                return Err(Error::InvalidPath(name));
            }
            names.push(name);
            values.push((mode, id));
        }
        let mut children = values
            .into_iter()
            .zip(&names)
            .map(|((mode, id), name)| TreeEntry {
                mode,
                name,
                oid: id.oid(),
            })
            .collect::<Vec<_>>();
        children.sort_unstable_by(tree::compare);
        let mut unique = BTreeSet::new();
        if children.iter().any(|entry| !unique.insert(entry.name)) {
            return Err(invalid());
        }
        self.write_loose_object(
            ObjectKind::Tree,
            &encode_tree(&children, self.object_hash())?,
        )
    }

    pub fn scripting_refs(&self, patterns: &[Vec<u8>]) -> Result<Vec<Reference>, Error> {
        let refs = self.references()?;
        let mut budget = crate::store::glob::budget();
        let mut selected = Vec::new();
        for reference in refs {
            let name = &reference.name;
            let mut matched = patterns.is_empty();
            for pattern in patterns {
                budget = budget
                    .checked_sub((name.len() + 1).saturating_mul(pattern.len()))
                    .ok_or(Error::UnsupportedCapability("reference pattern work limit"))?;
                if name == pattern
                    || name
                        .strip_prefix(pattern.as_slice())
                        .is_some_and(|suffix| suffix.starts_with(b"/") || pattern.ends_with(b"/"))
                    || crate::store::glob::wild(pattern, name, false, true)
                {
                    matched = true;
                    break;
                }
            }
            if matched {
                selected.push(reference);
            }
        }
        Ok(selected)
    }

    /// Resolve `revision` and return its raw blob bytes, failing if it is not a
    /// blob object.
    pub fn read_blob(&self, revision: &BStr) -> Result<Vec<u8>, Error> {
        let id = self.resolve(revision)?;
        let object = ObjectReader::new(self)?.by_id(id)?;
        if object.kind != ObjectKind::Blob {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Blob,
                actual: object.kind,
            });
        }
        Ok(object.data)
    }
}

/// Summary of loose objects eligible for (or removed by) `prune-packed`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrunePackedReport {
    /// Object IDs of loose objects that are already stored in a pack.
    pub removed: Vec<ObjectId>,
    /// Loose object relative paths under `objects/` (e.g. `ab/cdef...`).
    pub paths: Vec<Vec<u8>>,
}

/// One entry decoded from a pack `.idx` v2 stream (`rgit show-index`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackIndexEntry {
    pub offset: u64,
    pub id: ObjectId,
    pub crc32: u32,
}

/// Parse and validate a pack `.idx` v2 stream, returning entries in index order.
pub fn parse_pack_index(raw: &[u8], hash: HashKind) -> Result<Vec<PackIndexEntry>, Error> {
    let width = hash.byte_len();
    let fanout_start = 8usize;
    let fanout_end = fanout_start + 256 * 4;
    if raw.len() < fanout_end + 2 * width {
        return Err(store_corrupt("pack index is truncated"));
    }
    if &raw[..4] != b"\xfftOc" {
        return Err(Error::UnsupportedCapability(
            "pack index format other than v2",
        ));
    }
    let version = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
    if version != 2 {
        return Err(Error::UnsupportedCapability(
            "pack index format other than v2",
        ));
    }

    // Verify trailing checksum over everything preceding the final hash digest.
    let body_end = raw
        .len()
        .checked_sub(width)
        .ok_or_else(|| store_corrupt("pack index trailer"))?;
    let expected = crate::store::loose::checksum(hash, &raw[..body_end])?;
    if expected.as_bytes() != &raw[body_end..] {
        return Err(store::Error::Checksum("object index").into());
    }

    let mut fanout = [0u32; 256];
    let mut prev = 0u32;
    for (i, slot) in fanout.iter_mut().enumerate() {
        let base = fanout_start + i * 4;
        let val = u32::from_be_bytes([raw[base], raw[base + 1], raw[base + 2], raw[base + 3]]);
        if val < prev {
            return Err(store_corrupt("non-monotonic pack index fanout"));
        }
        *slot = val;
        prev = val;
    }

    let count = usize::try_from(fanout[255])
        .map_err(|_| store_corrupt("pack index object count overflow"))?;
    if count > 16_777_216 {
        return Err(store::Error::Limit("pack index object count").into());
    }

    let oids_start = fanout_end;
    let crcs_start = count
        .checked_mul(width)
        .and_then(|n| oids_start.checked_add(n))
        .ok_or_else(|| store_corrupt("pack index length overflow"))?;
    let off32_start = count
        .checked_mul(4)
        .and_then(|n| crcs_start.checked_add(n))
        .ok_or_else(|| store_corrupt("pack index length overflow"))?;
    let off64_start = count
        .checked_mul(4)
        .and_then(|n| off32_start.checked_add(n))
        .ok_or_else(|| store_corrupt("pack index length overflow"))?;
    let trailer_len = 2 * width;
    let fixed_len = off64_start
        .checked_add(trailer_len)
        .ok_or_else(|| store_corrupt("pack index length overflow"))?;
    let extra_bytes = raw
        .len()
        .checked_sub(fixed_len)
        .ok_or_else(|| store_corrupt("pack index is truncated"))?;
    if !extra_bytes.is_multiple_of(8) {
        return Err(store_corrupt("pack index large offset table misaligned"));
    }
    let large_count = extra_bytes / 8;

    let mut entries = Vec::with_capacity(count);
    let mut prev_oid: Option<&[u8]> = None;
    for i in 0..count {
        let oid_bytes = &raw[oids_start + i * width..oids_start + (i + 1) * width];
        if let Some(prev) = prev_oid
            && oid_bytes <= prev
        {
            return Err(store_corrupt("unsorted or duplicate OID in pack index"));
        }
        prev_oid = Some(oid_bytes);
        let id = ObjectId::from(rgit_kernel::oid::Oid::from_bytes(hash, oid_bytes)?);
        let c = crcs_start + i * 4;
        let crc32 = u32::from_be_bytes([raw[c], raw[c + 1], raw[c + 2], raw[c + 3]]);
        let o = off32_start + i * 4;
        let off32 = u32::from_be_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]);
        let offset = if off32 & 0x8000_0000 == 0 {
            u64::from(off32)
        } else {
            let idx = (off32 & 0x7fff_ffff) as usize;
            if idx >= large_count {
                return Err(store_corrupt("pack index large offset out of bounds"));
            }
            let b = off64_start + idx * 8;
            u64::from_be_bytes([
                raw[b],
                raw[b + 1],
                raw[b + 2],
                raw[b + 3],
                raw[b + 4],
                raw[b + 5],
                raw[b + 6],
                raw[b + 7],
            ])
        };
        entries.push(PackIndexEntry { offset, id, crc32 });
    }
    Ok(entries)
}

/// Extract a 40- or 64-hex commit OID from the PAX global header `comment=`
/// record of a `git archive` / `rgit archive` tar stream.
pub fn tar_commit_id(input: &[u8]) -> Option<ObjectId> {
    if input.len() < 512 {
        return None;
    }
    let header = &input[..512];
    // Git writes a PAX global extended header (typeflag 'g') as the first block.
    if header[156] != b'g' {
        return None;
    }
    // Verify ustar tar checksum so non-tar binary input is rejected cleanly.
    let stored_sum = parse_tar_octal(&header[148..156])?;
    let mut unsigned_sum = 0u64;
    let mut signed_sum = 0i64;
    for (i, &b) in header.iter().enumerate() {
        let byte = if (148..156).contains(&i) { b' ' } else { b };
        unsigned_sum += u64::from(byte);
        signed_sum += i64::from(byte as i8);
    }
    if stored_sum != unsigned_sum && Some(stored_sum) != u64::try_from(signed_sum).ok() {
        return None;
    }

    let size = usize::try_from(parse_tar_octal(&header[124..136])?).ok()?;
    let payload_end = 512usize.checked_add(size)?;
    let payload = input.get(512..payload_end)?;

    // Parse PAX records: `<len> <key>=<value>\n`
    let mut rest = payload;
    while !rest.is_empty() {
        let space = rest.iter().position(|&b| b == b' ')?;
        let len_str = std::str::from_utf8(&rest[..space]).ok()?;
        let rec_len: usize = len_str.parse().ok()?;
        if rec_len <= space + 1 || rec_len > rest.len() {
            return None;
        }
        let record = &rest[space + 1..rec_len];
        rest = &rest[rec_len..];
        let record = record.strip_suffix(b"\n")?;
        if let Some(value) = record.strip_prefix(b"comment=") {
            let trimmed = value.strip_suffix(b"\n").unwrap_or(value);
            if (trimmed.len() == 40 || trimmed.len() == 64)
                && trimmed.iter().all(u8::is_ascii_hexdigit)
                && let Ok(oid) = ObjectId::from_hex(trimmed)
            {
                return Some(oid);
            }
        }
    }
    None
}

fn parse_tar_octal(field: &[u8]) -> Option<u64> {
    let trimmed: &[u8] = field.split(|&b| b == 0).next().unwrap_or(b"").trim_ascii();
    if trimmed.is_empty() {
        return Some(0);
    }
    let s = std::str::from_utf8(trimmed).ok()?;
    u64::from_str_radix(s, 8).ok()
}

/// Write `data` to a uniquely named `.merge_file_XXXXXX` file in `directory`
/// without overwriting any existing file, returning the created basename.
pub fn write_unpack_file(directory: &std::path::Path, data: &[u8]) -> Result<String, Error> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    const ALPHABET: &[u8; 62] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let pid = u64::from(std::process::id());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);

    for attempt in 0..256u64 {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        // SplitMix64 mixing for collision-free 6-char base62 suffix.
        let mut x = nanos
            .wrapping_add(pid.wrapping_mul(0x9e37_79b9_7f4a_7c15))
            .wrapping_add(seq.wrapping_mul(0xbf58_476d_1ce4_e5b9))
            .wrapping_add(attempt.wrapping_mul(0x94d0_49bb_1331_11eb));
        let mut name = String::from(".merge_file_");
        for _ in 0..6 {
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^= x >> 31;
            name.push(ALPHABET[(x as usize) % ALPHABET.len()] as char);
        }
        let path = directory.join(&name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(data)?;
                file.flush()?;
                return Ok(name);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Err(Error::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate unique .merge_file_XXXXXX filename",
    )))
}
