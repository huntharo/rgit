//! Object alternates (`objects/info/alternates`).
//!
//! The file lists additional object directories, one per line, that the
//! repository may read objects from. The format follows the public
//! gitrepository-layout manual: blank lines and lines starting with `#` are
//! skipped, a line starting with `"` uses Git's C-style quoting, and a
//! relative path is resolved against the object directory that lists it.
//! Leading or trailing whitespace is part of the path.
//!
//! Alternate stores are read-only from this repository's point of view.
//! Each is opened as its own filesystem root and reads below it stay
//! anchored. A store that is listed again, directly or through a cycle, is
//! ignored, as is the repository's own object directory. Stores reached
//! through more than [`MAX_NESTING`] nested alternates files contribute
//! their objects but not their own alternates, as in C Git. Missing or
//! non-directory entries are ignored. A symlinked or special alternates
//! file is refused.

use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
};

use crate::fsx::{Anchor, FileId, Kind, Root};

use super::Error;

/// Alternates files of stores nested deeper than this are not read.
pub(crate) const MAX_NESTING: usize = 5;
/// Bound on the total number of alternate stores one repository can reach.
pub(crate) const MAX_STORES: usize = 256;
/// Bound on the size of one alternates file.
pub(crate) const FILE_LIMIT: usize = 1024 * 1024;

const FILE: &[u8] = b"info/alternates";

impl crate::Repository {
    /// Add caller-supplied stores to an object query only. Transport,
    /// quarantine and publication continue to use local_object_database.
    pub fn with_read_alternates(
        mut self,
        base: &Path,
        paths: &std::ffi::OsStr,
    ) -> Result<Self, Error> {
        let separator = if cfg!(windows) { b';' } else { b':' };
        let mut input = paths.as_encoded_bytes();
        while !input.is_empty() {
            let (entry, tail) = if let Some(rest) = input.strip_prefix(b"\"") {
                super::attributes::unquote(rest)
                    .ok_or(Error::Malformed("quoted alternate directory"))?
            } else {
                let end = input
                    .iter()
                    .position(|b| *b == separator)
                    .unwrap_or(input.len());
                (input[..end].to_vec(), &input[end..])
            };
            if !entry.is_empty() {
                self.inner.read_alternates.push(resolve(base, &entry)?);
            }
            if tail.is_empty() {
                break;
            }
            input = tail
                .strip_prefix(&[separator])
                .ok_or(Error::Malformed("alternate separator"))?;
        }
        Ok(self)
    }

    pub fn alternate_ref_tips(
        &self,
        directory: &Path,
        overrides: &[std::ffi::OsString],
    ) -> Result<Vec<crate::ObjectId>, Error> {
        let settings = self.config_stack(directory, None, true, overrides)?;
        let mut prefixes: &[u8] = b"";
        for entry in settings.iter().map(|setting| &setting.entry) {
            if super::config_stack::matches_key(entry, b"core.alternateRefsCommand")? {
                return Err(Error::Unsupported("core.alternateRefsCommand"));
            }
            if super::config_stack::matches_key(entry, b"core.alternateRefsPrefixes")? {
                prefixes = entry.value.as_deref().unwrap_or_default();
            }
        }
        let mut tips = Vec::new();
        let mut seen = HashSet::new();
        for store in load_with(
            &self.inner.shared().sub(b"objects")?,
            &self.inner.read_alternates,
        )? {
            let path = store.display_path();
            if path.file_name() != Some(std::ffi::OsStr::new("objects")) {
                continue;
            }
            let Some(parent) = path.parent() else {
                continue;
            };
            let alternate = match super::Repository::open_transport(parent) {
                Ok(repo) => repo,
                Err(Error::NotRepository(_)) => continue,
                Err(err) => return Err(err),
            };
            for reference in alternate.reference_names_and_ids()? {
                if (prefixes.is_empty()
                    || prefixes
                        .split(u8::is_ascii_whitespace)
                        .any(|p| !p.is_empty() && reference.name.starts_with(p)))
                    && seen.insert(crate::ObjectId::from(reference.oid))
                {
                    tips.push(reference.oid.into());
                }
            }
        }
        Ok(tips)
    }
}

/// Every alternate object directory reachable from `objects`, in
/// breadth-first order.
pub(crate) fn load(objects: &Anchor) -> Result<Vec<Anchor>, Error> {
    load_with(objects, &[])
}

pub(super) fn load_with(objects: &Anchor, extra: &[PathBuf]) -> Result<Vec<Anchor>, Error> {
    let first = read_file(objects)?;
    if first.is_none() && extra.is_empty() {
        return Ok(Vec::new());
    }
    let mut seen = HashSet::new();
    seen.insert(identity(objects)?);
    let mut stores = Vec::new();
    let mut pending = VecDeque::new();
    let mut roots = extra.to_vec();
    if let Some(contents) = first {
        for entry in entries(&contents) {
            roots.push(resolve(objects.display_path(), &entry)?);
        }
    }
    pending.push_back((roots, 0usize));
    while let Some((paths, depth)) = pending.pop_front() {
        for path in paths {
            let Some(anchor) = open_store(&path)? else {
                continue;
            };
            if !seen.insert(identity(&anchor)?) {
                continue;
            }
            if stores.len() == MAX_STORES {
                return Err(Error::Limit("object alternates"));
            }
            let nested = depth + 1;
            // C Git reads the alternates of a store only within its nesting
            // bound; deeper stores still contribute their own objects.
            if nested <= MAX_NESTING
                && let Some(next) = read_file(&anchor)?
            {
                let children = entries(&next)
                    .iter()
                    .map(|entry| resolve(&path, entry))
                    .collect::<Result<_, _>>()?;
                pending.push_back((children, nested));
            }
            stores.push(anchor);
        }
    }
    Ok(stores)
}

/// Read an alternates file if present. A symlink or special file is refused
/// rather than followed.
pub(crate) fn read_file(objects: &Anchor) -> Result<Option<Vec<u8>>, Error> {
    match objects.lstat(FILE)? {
        None => Ok(None),
        Some(meta) if matches!(meta.kind, Kind::File { .. }) => {
            super::read_optional(objects, FILE, FILE_LIMIT)
        }
        Some(_) => Err(Error::Unsupported("symlinked or special alternates file")),
    }
}

/// The path entries of an alternates file, in order.
pub(crate) fn entries(contents: &[u8]) -> Vec<Vec<u8>> {
    contents
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty() && !line.starts_with(b"#"))
        .map(|line| {
            line.strip_prefix(b"\"")
                .and_then(super::attributes::unquote)
                .map_or_else(|| line.to_vec(), |(path, _)| path)
        })
        .filter(|path| !path.is_empty())
        .collect()
}

/// Quote a path for an alternates file when a literal line would not read
/// back as the same bytes.
pub(crate) fn quote(path: &[u8]) -> Vec<u8> {
    let plain = !path.is_empty()
        && !path.starts_with(b"\"")
        && !path.starts_with(b"#")
        && path.iter().all(|&byte| byte >= 0x20 && byte != 0x7f);
    if plain {
        return path.to_vec();
    }
    let mut quoted = vec![b'"'];
    for &byte in path {
        match byte {
            b'"' | b'\\' => quoted.extend([b'\\', byte]),
            b'\t' => quoted.extend(b"\\t"),
            b'\n' => quoted.extend(b"\\n"),
            b'\r' => quoted.extend(b"\\r"),
            0..0x20 | 0x7f => quoted.extend(format!("\\{byte:03o}").bytes()),
            _ => quoted.push(byte),
        }
    }
    quoted.push(b'"');
    quoted
}

fn resolve(base: &Path, entry: &[u8]) -> Result<PathBuf, Error> {
    let path = super::config_stack::native_path(entry)
        .map_err(|_| Error::Malformed("alternate object directory path"))?;
    Ok(if path.is_absolute() {
        path
    } else {
        base.join(path)
    })
}

fn open_store(path: &Path) -> Result<Option<Anchor>, Error> {
    match Anchor::open(path, Root::Alternate) {
        Ok(anchor) => Ok(Some(anchor)),
        Err(crate::Error::Io(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// Bulk check borrowed graph rows using the same bounded positional index
/// reader and pack trailer checks as local walks. If the rows span stores,
/// are loose or require a MIDX-only pack, let the ordinary ODB walk decide.
pub(super) fn covers(
    store: &Anchor,
    hash: super::HashKind,
    graph: &super::commit_graph::WalkGraph,
    positions: &[u32],
) -> Result<bool, Error> {
    if store.lstat(b"pack")?.is_none() {
        return Ok(false);
    }
    let dir = store.sub(b"pack")?;
    let mut pending = positions.to_vec();
    graph.sort_by_id(&mut pending);
    pending.dedup();
    let mut budget = super::pack::MAX_POSITIONAL_INDEX_BYTES;
    for (name, _) in dir.read_dir_types(b"")? {
        if !super::midx::valid_idx(&name, hash) {
            continue;
        }
        let mut point = super::pack::point::PointIndex::open(&dir, &name, hash, &mut budget)?;
        point.mark_present(&mut pending, |pos| graph.id(pos))?;
        let pack = [&name[..name.len() - 4], b".pack"].concat();
        super::pack::check_pack_trailer(&dir, &pack, point.pack_hash)?;
        pending.retain(|&pos| pos != u32::MAX);
        if pending.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Check whether a verified reachability bitmap in any alternate store covers
/// the complete closure of `wants`. Any corrupt `.idx`, `.pack` trailer, or
/// `.bitmap` returns an error; uncovered roots return `Ok(false)`.
pub(crate) fn bitmap_covers_all(
    objects: &Anchor,
    db: &super::odb::ObjectDatabase,
    hash: super::HashKind,
    wants: &[super::Oid],
) -> Result<bool, Error> {
    if wants.is_empty() {
        return Ok(true);
    }
    for store in load(objects)? {
        let Some(files) = super::bitmap::BitmapFiles::open(&store)? else {
            continue;
        };
        if files
            .query(
                db,
                hash,
                wants,
                &[],
                super::bitmap::Query::Count {
                    commits_only: false,
                },
            )?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

struct AlternatePackEntry {
    dir: Anchor,
    pack_name: Vec<u8>,
    point: super::pack::point::PointIndex,
    pack: Option<super::pack::Pack>,
}

/// Verified non-promisor alternate pack indexes with lazy positional kind lookups.
pub(crate) struct AlternatePackSet {
    hash: super::HashKind,
    packs: Vec<AlternatePackEntry>,
}

impl AlternatePackSet {
    /// Verify that every alternate store is non-promisor (no `.promisor` markers)
    /// and that every `.idx` file has a valid v2 header/bounds plus a companion
    /// `.pack` with a matching trailer hash. Returns `Ok(None)` if any alternate
    /// has a `.promisor` marker (partial clone donor), or an `Err` on corrupt
    /// `.idx`/`.pack` trailers.
    pub(crate) fn open_non_promisor(
        objects: &Anchor,
        hash: super::HashKind,
    ) -> Result<Option<Self>, Error> {
        let mut budget = super::pack::MAX_POSITIONAL_INDEX_BYTES;
        let mut packs = Vec::new();
        for store in load(objects)? {
            if store.lstat(b"pack")?.is_none() {
                continue;
            }
            let dir = store.sub(b"pack")?;
            let mut idx_files = Vec::new();
            for (name, _) in dir.read_dir_types(b"")? {
                if name.ends_with(b".promisor") {
                    return Ok(None);
                }
                if super::midx::valid_idx(&name, hash) {
                    idx_files.push(name);
                }
            }
            for name in idx_files {
                let point = super::pack::point::PointIndex::open(&dir, &name, hash, &mut budget)?;
                let stem = &name[..name.len() - 4];
                let hex = stem
                    .strip_prefix(b"pack-")
                    .ok_or(Error::Malformed("alternate pack index name"))?;
                let expected = super::oid_from_hex(hash, hex)?;
                if point.pack_hash != expected {
                    return Err(Error::Checksum("alternate pack index"));
                }
                let pack_name = [stem, b".pack"].concat();
                super::pack::check_pack_trailer(&dir, &pack_name, expected)?;
                packs.push(AlternatePackEntry {
                    dir: dir.clone(),
                    pack_name,
                    point,
                    pack: None,
                });
            }
        }
        Ok(Some(Self { hash, packs }))
    }

    /// Resolve an object's kind directly from verified alternate pack headers
    /// using bounded positional index pages (no full `.idx` load or inflation).
    /// Returns `Ok(None)` if the object is absent or uses a REF_DELTA base.
    pub(crate) fn packed_kind(
        &mut self,
        oid: super::Oid,
    ) -> Result<Option<super::ObjectKind>, Error> {
        for alt in &mut self.packs {
            let Some(mut entry) = alt.point.find(oid)? else {
                continue;
            };
            if alt.pack.is_none() {
                alt.pack = Some(super::pack::Pack::open_indexed(
                    &alt.dir,
                    &alt.pack_name,
                    self.hash,
                    None,
                    Some(&alt.point),
                    false,
                    false,
                )?);
            }
            let pack = alt
                .pack
                .as_mut()
                .ok_or(Error::Malformed("missing alternate pack handle"))?;
            for _ in 0..=64 {
                match pack.point_kind(entry)? {
                    super::pack::Kind::Object(kind) => return Ok(Some(kind)),
                    super::pack::Kind::Offset(off) => {
                        entry = super::pack::Entry::from_offset(off, None);
                    }
                    super::pack::Kind::Reference(_) => return Ok(None),
                }
            }
            return Err(Error::Limit("delta depth"));
        }
        Ok(None)
    }
}

/// Stage raw compressed pack records for `selected` (sorted, deduplicated OIDs)
/// from `objects` and all reachable alternate stores directly into `writer`
/// (preserving OFS_DELTA chains and loose-object precedence). Returns the sorted
/// list of OIDs that were NOT staged (loose objects or deltas whose base was
/// excluded), so the caller can emit those via `ReadSession::read` + `writer.add`.
/// Callers MUST cryptographically verify every staged record in quarantine.
pub(crate) fn stage_selected_from_stores<W: std::io::Write, E>(
    objects: &Anchor,
    hash: super::HashKind,
    selected: &[super::Oid],
    writer: &mut super::pack::write::PackWriter<W>,
    cancel: impl Fn() -> Result<(), E>,
) -> Result<Vec<super::Oid>, E>
where
    E: From<Error> + From<crate::Error>,
{
    use std::collections::HashMap;

    if selected.is_empty() {
        return Ok(Vec::new());
    }
    let mut stores = vec![objects.clone()];
    stores.extend(load(objects)?);

    let mut remaining: Vec<super::Oid> = selected.to_vec();
    let mut deferred_loose: Vec<super::Oid> = Vec::new();
    let mut compressed = Vec::new();
    writer.reserve_planned(selected.len());

    for store in &stores {
        if remaining.is_empty() {
            break;
        }
        // Preserve loose-object precedence: defer any OID present as a loose
        // file in this store so the caller reads the authoritative loose copy.
        let mut present_shards = [false; 256];
        let mut any_loose_shard = false;
        for (name, kind) in store.read_dir(b"").map_err(Error::from)? {
            if kind == Kind::Dir
                && name.len() == 2
                && let (Some(hi), Some(lo)) = (hex_nibble(name[0]), hex_nibble(name[1]))
            {
                present_shards[(hi << 4) | lo] = true;
                any_loose_shard = true;
            }
        }
        if any_loose_shard {
            let mut loose_cache = super::odb::LooseShardBloomCache::new();
            let mut kept = Vec::with_capacity(remaining.len());
            for id in remaining {
                let shard = id.as_bytes()[0] as usize;
                if present_shards[shard] {
                    loose_cache.populate_on_miss(store, id);
                    if loose_cache.may_contain(id) {
                        let hex = id.to_hex().map_err(crate::Error::from)?;
                        let mut rel = Vec::with_capacity(hex.len() + 1);
                        rel.extend_from_slice(&hex[..2]);
                        rel.push(b'/');
                        rel.extend_from_slice(&hex[2..]);
                        if store.lstat(&rel).map_err(Error::from)?.is_some() {
                            deferred_loose.push(id);
                            continue;
                        }
                    }
                }
                kept.push(id);
            }
            remaining = kept;
        }
        if remaining.is_empty() || store.lstat(b"pack").map_err(Error::from)?.is_none() {
            continue;
        }
        let dir = store.sub(b"pack").map_err(Error::from)?;
        let mut idx_names: Vec<Vec<u8>> = dir
            .read_dir_types(b"")
            .map_err(Error::from)?
            .into_iter()
            .filter_map(|(name, _)| super::midx::valid_idx(&name, hash).then_some(name))
            .collect();
        idx_names.sort();

        for idx_name in idx_names {
            if remaining.is_empty() {
                break;
            }
            let Some(raw) =
                super::pack::read_index(&dir, &idx_name, hash, super::odb::PACK_INDEX_LIMIT)?
            else {
                continue;
            };
            let index = super::pack::Index::parse(hash, raw)?;
            let count = index.object_count();
            let mut matched: Vec<(u32, super::Oid)> = Vec::new();
            let mut unmatched: Vec<super::Oid> = Vec::new();
            if remaining.len().saturating_mul(8) >= count && count > 0 {
                // Both `remaining` and `index.raw_oids()` are sorted by OID.
                // Map OID-table row -> physical pack order in O(N), then merge
                // linearly with zero binary searches.
                let mut row_to_order = vec![0u32; count];
                for order in 0..count {
                    row_to_order[index.row_at_order(order)] = order as u32;
                }
                let width = hash.byte_len();
                let oids = index.raw_oids();
                let mut row = 0usize;
                for &id in &remaining {
                    let target = id.as_bytes();
                    while row < count && &oids[row * width..(row + 1) * width] < target {
                        row += 1;
                    }
                    if row < count && &oids[row * width..(row + 1) * width] == target {
                        matched.push((row_to_order[row], id));
                        row += 1;
                    } else {
                        unmatched.push(id);
                    }
                }
            } else {
                for &id in &remaining {
                    if let Some(entry) = index.find(id)? {
                        matched.push((entry.position, id));
                    } else {
                        unmatched.push(id);
                    }
                }
            }
            if matched.is_empty() {
                continue;
            }
            let stem = &idx_name[..idx_name.len() - 4];
            let pack_name = [stem, b".pack"].concat();
            let mut pack = super::pack::Pack::open(&dir, &pack_name, hash, Some(&index))?;
            pack.check_trailer()?;
            pack.sequential_reads();

            matched.sort_unstable_by_key(|&(pos, _)| pos);
            let mut emitted_by_offset: HashMap<u64, (super::Oid, u64, u8)> =
                HashMap::with_capacity(matched.len());
            let mut skipped: Vec<super::Oid> = Vec::new();
            for (pos, id) in matched {
                cancel()?;
                let entry = index.entry_at(pos as usize)?;
                let record = pack.read_compressed(entry, &mut compressed)?;
                let base = match record.kind {
                    super::pack::Kind::Object(_) => None,
                    super::pack::Kind::Offset(base_off) => {
                        match emitted_by_offset.get(&base_off).copied() {
                            Some(b) => Some(b),
                            None => {
                                skipped.push(id);
                                continue;
                            }
                        }
                    }
                    super::pack::Kind::Reference(base_id) => {
                        match index
                            .find_offset(base_id)?
                            .and_then(|off| emitted_by_offset.get(&off).copied())
                        {
                            Some(b) => Some(b),
                            None => {
                                skipped.push(id);
                                continue;
                            }
                        }
                    }
                };
                if let Some((offset, crc, depth)) = writer.emit_reused(&record, base)? {
                    emitted_by_offset.insert(entry.offset, (id, offset, depth));
                    writer.push_planned(id, offset, crc);
                } else {
                    skipped.push(id);
                }
                if compressed.capacity() > 1024 * 1024 {
                    compressed = Vec::new();
                }
            }
            if !skipped.is_empty() {
                unmatched.extend(skipped);
                unmatched.sort_unstable();
            }
            remaining = unmatched;
        }
    }
    remaining.extend(deferred_loose);
    Ok(remaining)
}

fn hex_nibble(byte: u8) -> Option<usize> {
    match byte {
        b'0'..=b'9' => Some(usize::from(byte - b'0')),
        b'a'..=b'f' => Some(usize::from(byte - b'a' + 10)),
        _ => None,
    }
}

/// Verify that every `.idx` file across all alternate stores has its
/// companion `.pack` with a matching trailer hash.
pub(crate) fn verify_pack_trailers(objects: &Anchor, hash: super::HashKind) -> Result<(), Error> {
    for store in load(objects)? {
        if store.lstat(b"pack")?.is_none() {
            continue;
        }
        let dir = store.sub(b"pack")?;
        for (name, _) in dir.read_dir_types(b"")? {
            if !super::midx::valid_idx(&name, hash) {
                continue;
            }
            let stem = &name[..name.len() - 4];
            let hex = stem
                .strip_prefix(b"pack-")
                .ok_or(Error::Malformed("alternate pack index name"))?;
            let expected = super::oid_from_hex(hash, hex)?;
            let pack = [stem, b".pack"].concat();
            super::pack::check_pack_trailer(&dir, &pack, expected)?;
        }
    }
    Ok(())
}

fn identity(anchor: &Anchor) -> Result<FileId, Error> {
    Ok(anchor.id()?)
}

#[cfg(test)]
mod tests {
    use super::{entries, quote};

    #[test]
    fn entries_skip_comments_and_blank_lines_and_unquote() {
        let parsed = entries(b"# c\n\n/a\n\"/b\\040c\\n\"\n  /d\n\"bad\\q\"\n/e\r\n#\n");
        assert_eq!(
            parsed,
            [
                b"/a".to_vec(),
                b"/b c\n".to_vec(),
                b"  /d".to_vec(),
                b"\"bad\\q\"".to_vec(),
                b"/e\r".to_vec(),
            ]
        );
    }

    #[test]
    fn quoting_round_trips_every_byte() {
        for byte in 0u8..=255 {
            let path = [b'/', b'p', byte, b'q'];
            let line = quote(&path);
            assert!(!line.contains(&b'\n'), "{byte}");
            assert_eq!(entries(&line), [path.to_vec()], "{byte}");
        }
        for path in [b"\"lead".as_slice(), b"#hash", b"/plain"] {
            assert_eq!(entries(&quote(path)), [path.to_vec()]);
        }
    }
}
