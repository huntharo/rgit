//! Bounded object reads and tag/commit peeling.
use std::collections::{BTreeMap, BTreeSet};

use crate::fsx::{Anchor, Kind};

use super::{
    Error, HashKind, ObjectKind, Oid, Repository, loose,
    midx::{Midx, valid_idx},
    oid_from_hex,
    pack::{self, Entry, Index, Pack},
    read_optional,
};

pub(super) const OBJECT_LIMIT: usize = 64 * 1024 * 1024;
const PACK_INDEX_LIMIT: usize = 32 * 1024 * 1024;
const INDEX_BUDGET: usize = 64 * 1024 * 1024;
const DELTA_BUDGET: usize = 64 * 1024 * 1024;
const PACK_LIMIT: usize = 96;
const PACK_CATALOG_RELOADS: usize = 2;
const DELTA_LIMIT: usize = 512;
const PEEL_LIMIT: usize = 64;

#[derive(Debug, PartialEq, Eq)]
pub struct Object {
    pub kind: ObjectKind,
    pub data: Vec<u8>,
}

impl Repository {
    pub fn object_database(&self) -> Result<ObjectDatabase, Error> {
        let mut db = self.raw_object_database()?;
        db.replacements = crate::replace::for_reads(self)?;
        Ok(db)
    }

    pub(crate) fn raw_object_database(&self) -> Result<ObjectDatabase, Error> {
        let mut db = self.local_object_database()?;
        if crate::transport::promisor::configured(self) {
            db.promisor = Some(Box::new(self.clone()));
        }
        Ok(db)
    }

    pub(crate) fn local_object_database(&self) -> Result<ObjectDatabase, Error> {
        ObjectDatabase::open(self.shared(), self.format().hash)
    }
}

/// An anchored view of the local object directory. Loose objects take
/// precedence. The pack catalog is loaded only when a packed read is needed.
pub struct ObjectDatabase {
    objects: Anchor,
    kind: HashKind,
    promisor: Option<Box<Repository>>,
    replacements: std::collections::BTreeMap<Oid, Oid>,
}

impl ObjectDatabase {
    pub(crate) fn open(shared: &Anchor, kind: HashKind) -> Result<Self, Error> {
        let objects = shared.sub(b"objects")?;
        if objects.lstat(b"info/alternates")?.is_some() {
            return Err(Error::Unsupported("object alternates"));
        }
        Ok(Self {
            objects,
            kind,
            promisor: None,
            replacements: Default::default(),
        })
    }

    pub(crate) fn prefetch(&self, ids: impl IntoIterator<Item = Oid>) -> Result<(), Error> {
        ReadSession::new(self).prefetch(ids)
    }

    pub fn read(&self, oid: Oid) -> Result<Object, Error> {
        let mut session = ReadSession::new(self);
        session.read(oid)
    }

    /// Peel a tag chain, and a commit to its tree when a tree is requested.
    pub fn peel(&self, oid: Oid, expected: ObjectKind) -> Result<(Oid, Object), Error> {
        let mut session = ReadSession::new(self);
        session.peel(oid, Some(expected))
    }

    /// Dereference annotated tags, stopping at any non-tag object.
    pub fn peel_tags(&self, oid: Oid) -> Result<(Oid, Object), Error> {
        let mut session = ReadSession::new(self);
        session.peel(oid, None)
    }
}

fn loose_path(oid: Oid) -> Result<Vec<u8>, Error> {
    let mut path = oid.to_hex()?;
    path.insert(2, b'/');
    Ok(path)
}

#[derive(Default)]
pub(crate) struct LoosePrefixes {
    fanouts: BTreeMap<[u8; 2], Vec<(Vec<u8>, Kind)>>,
}

pub(crate) struct ReadSession<D> {
    db: D,
    catalog: Option<Option<Catalog>>,
}

impl<D: std::borrow::Borrow<ObjectDatabase>> ReadSession<D> {
    pub(crate) fn new(db: D) -> Self {
        Self { db, catalog: None }
    }

    pub(crate) fn replacement_oid(&self, oid: Oid) -> Result<Oid, Error> {
        crate::replace::resolve(&self.db.borrow().replacements, oid)
    }

    pub(crate) fn read(&mut self, oid: Oid) -> Result<Object, Error> {
        let oid = self.replacement_oid(oid)?;
        let db = self.db.borrow();
        if oid.kind() != db.kind {
            return Err(Error::Malformed("object ID for this repository"));
        }
        if let Some(object) = loose::read(&db.objects, oid)? {
            return Ok(object);
        }
        self.read_packed(oid)
    }

    pub(crate) fn read_packed(&mut self, oid: Oid) -> Result<Object, Error> {
        match self.read_packed_local(oid) {
            Err(Error::MissingObject(missing))
                if missing == oid && self.db.borrow().promisor.is_some() =>
            {
                self.prefetch([oid])?;
                if let Some(object) = loose::read(&self.db.borrow().objects, oid)? {
                    return Ok(object);
                }
                self.read_packed_local(oid)
            }
            result => result,
        }
    }

    pub(crate) fn prefetch(&mut self, ids: impl IntoIterator<Item = Oid>) -> Result<(), Error> {
        if self.db.borrow().promisor.is_none() {
            return Ok(());
        }
        // Another process may already have installed a promised pack.
        self.catalog = None;
        let mut missing = BTreeSet::new();
        for oid in ids {
            if !self.contains_local(oid)? {
                missing.insert(oid);
            }
        }
        if let Some(repo) = &self.db.borrow().promisor {
            crate::transport::promisor::fetch_missing(repo, missing)?;
        }
        self.catalog = None;
        Ok(())
    }

    pub(crate) fn contains_local(&mut self, oid: Oid) -> Result<bool, Error> {
        let db = self.db.borrow();
        if oid.kind() != db.kind {
            return Err(Error::Malformed("object ID for this repository"));
        }
        if db.objects.lstat(&loose_path(oid)?)?.is_some() {
            return Ok(true);
        }
        self.with_catalog(|_, catalog| {
            Ok(match catalog {
                Some(catalog) => catalog.lookup(oid)?.is_some(),
                None => false,
            })
        })
    }

    fn read_packed_local(&mut self, oid: Oid) -> Result<Object, Error> {
        self.with_catalog(|db, catalog| {
            let catalog = catalog.ok_or(Error::MissingObject(oid))?;
            let (slot, entry) = catalog.lookup(oid)?.ok_or(Error::MissingObject(oid))?;
            Self::resolve_entry(db, catalog, slot, entry)
        })
    }

    fn with_catalog<T>(
        &mut self,
        mut read: impl FnMut(&ObjectDatabase, Option<&mut Catalog>) -> Result<T, CatalogError>,
    ) -> Result<T, Error> {
        let db = self.db.borrow();
        let mut reloads = PACK_CATALOG_RELOADS;
        loop {
            if self.catalog.is_none() {
                self.catalog = Some(Catalog::open(&db.objects, db.kind)?);
            }
            let result = read(db, self.catalog.as_mut().and_then(Option::as_mut));
            if matches!(result, Err(CatalogError::Unavailable(_))) {
                // Repack can retire a discovered file before its lazy open.
                // Restart the whole lookup so indexes, MIDX offsets, and
                // delta slots are all from the same refreshed catalog.
                self.catalog = None;
                if reloads > 0 {
                    reloads -= 1;
                    continue;
                }
            }
            return result.map_err(Error::from);
        }
    }

    fn resolve_entry(
        db: &ObjectDatabase,
        catalog: &mut Catalog,
        mut slot: usize,
        mut entry: Entry,
    ) -> Result<Object, CatalogError> {
        let mut visited = BTreeSet::new();
        let mut deltas = Vec::new();
        let mut bytes = 0;
        let mut object = loop {
            if !visited.insert((slot, entry.offset)) {
                return Err(Error::DeltaCycle.into());
            }
            let (kind, data) = catalog.read(slot, entry)?;
            if let pack::Kind::Object(kind) = kind {
                let object = Object { kind, data };
                if let Some(oid) = entry.oid {
                    loose::verify(oid, &object)?;
                }
                break object;
            }
            if deltas.len() == DELTA_LIMIT {
                return Err(Error::Limit("delta depth").into());
            }
            bytes += data.len();
            if bytes > DELTA_BUDGET {
                return Err(Error::Limit("delta chain instructions").into());
            }
            deltas.push((entry.oid, data));
            match kind {
                pack::Kind::Object(_) => return Err(Error::Malformed("delta kind").into()),
                pack::Kind::Offset(offset) => entry = catalog.at(slot, offset, None)?,
                pack::Kind::Reference(base) => {
                    // A closed pack normally contains its base. Keep this
                    // lookup pack-local first even if MIDX chose a duplicate.
                    if let Some(base_entry) = catalog
                        .index(slot)?
                        .map(|index| index.find(base))
                        .transpose()?
                        .flatten()
                    {
                        entry = base_entry;
                    } else if let Some(object) = loose::read(&db.objects, base)? {
                        break object;
                    } else {
                        (slot, entry) = catalog.lookup(base)?.ok_or(Error::MissingObject(base))?;
                    }
                }
            }
        };
        for (id, delta) in deltas.into_iter().rev() {
            object.data = pack::apply_delta(&object.data, &delta)?;
            if let Some(id) = id {
                loose::verify(id, &object)?;
            }
        }
        Ok(object)
    }

    /// Inventory every on-disk pack index, including duplicate copies the
    /// MIDX would hide. Full verification decodes each physical record.
    pub(crate) fn pack_inventory(&mut self, verify: bool) -> Result<PackInventory, Error> {
        self.with_catalog(|db, catalog| Self::inventory(db, catalog, verify))
    }

    pub(crate) fn physical_pack_inventory(&self, verify: bool) -> Result<PackInventory, Error> {
        let db = self.db.borrow();
        let mut catalog = Catalog::open_with_midx(&db.objects, db.kind, false)?;
        Ok(Self::inventory(db, catalog.as_mut(), verify)?)
    }

    pub(crate) fn packed_ids(&mut self) -> Result<Vec<Oid>, Error> {
        self.with_catalog(|db, catalog| {
            let mut ids = BTreeSet::new();
            if let Some(catalog) = catalog {
                if let Some(midx) = &catalog.midx {
                    for id in midx.with_prefix(db.kind, b"", 0) {
                        ids.insert(id?);
                    }
                }
                for slot in 0..catalog.slots.len() {
                    if let Some(index) = catalog.index(slot)? {
                        for row in index.rows() {
                            ids.insert(row?.0);
                        }
                    }
                }
            }
            Ok(ids.into_iter().collect())
        })
    }

    fn inventory(
        db: &ObjectDatabase,
        catalog: Option<&mut Catalog>,
        verify: bool,
    ) -> Result<PackInventory, CatalogError> {
        let Some(catalog) = catalog else {
            return Ok(BTreeMap::new());
        };
        let mut result = BTreeMap::new();
        for slot in 0..catalog.slots.len() {
            let name = catalog.slots[slot].idx_name.clone();
            let pack_name = pack_name(&name)?;
            let Some(meta) = catalog.pack_dir.lstat(&pack_name).map_err(Error::from)? else {
                return Err(CatalogError::Unavailable(
                    "missing or non-regular indexed pack",
                ));
            };
            if !matches!(meta.kind, Kind::File { .. }) {
                return Err(Error::Malformed("missing or non-regular indexed pack").into());
            }
            let index = catalog
                .index(slot)?
                .ok_or(Error::Malformed("MIDX pack has no index"))?;
            let rows = index.rows().collect::<Result<BTreeMap<_, _>, _>>()?;
            if verify {
                catalog.open_pack(slot)?;
                for &offset in rows.values() {
                    let entry = catalog.at(slot, offset, None)?;
                    Self::resolve_entry(db, catalog, slot, entry)?;
                }
            }
            result.insert(name, rows);
        }
        if let Some(midx) = &catalog.midx {
            let mut indexed_ids = BTreeSet::new();
            for oid in midx.with_prefix(db.kind, b"", 0) {
                let oid = oid?;
                let (slot, offset) = midx.find(oid).ok_or(Error::Malformed("MIDX lookup"))?;
                if result[&catalog.slots[slot].idx_name].get(&oid) != Some(&offset) {
                    return Err(Error::Malformed("MIDX disagrees with pack index").into());
                }
                indexed_ids.insert(oid);
            }
            for name in &midx.names {
                if result[name].keys().any(|oid| !indexed_ids.contains(oid)) {
                    return Err(Error::Malformed("object absent from MIDX").into());
                }
            }
        }
        Ok(result)
    }

    pub(crate) fn resolve_prefix(&mut self, hex: &[u8]) -> Result<Option<Oid>, Error> {
        self.with_catalog(|db, catalog| Self::find_prefix(db, catalog, hex, None))
    }

    pub(crate) fn resolve_prefix_cached(
        &mut self,
        hex: &[u8],
        loose: &mut LoosePrefixes,
    ) -> Result<Option<Oid>, Error> {
        self.with_catalog(|db, catalog| Self::find_prefix(db, catalog, hex, Some(loose)))
    }

    fn find_prefix(
        db: &ObjectDatabase,
        catalog: Option<&mut Catalog>,
        hex: &[u8],
        loose: Option<&mut LoosePrefixes>,
    ) -> Result<Option<Oid>, CatalogError> {
        let width = db.kind.byte_len();
        let mut full = [b'0'; 64];
        full[..hex.len()].copy_from_slice(hex);
        let lower = Oid::from_hex(&full[..width * 2]).map_err(Error::from)?;
        let prefix = &lower.as_bytes()[..hex.len().div_ceil(2)];
        let mut result = None;
        let mut record = |oid| {
            if result.is_some_and(|previous| previous != oid) {
                return Err(Error::Malformed("ambiguous abbreviated object ID"));
            }
            result = Some(oid);
            Ok(())
        };
        let fanout = [hex[0], hex[1]];
        let load = || -> Result<_, Error> {
            if db.objects.lstat(&fanout)?.is_some() {
                Ok(db.objects.read_dir(&fanout)?)
            } else {
                Ok(Vec::new())
            }
        };
        let sorted = loose.is_some();
        let local;
        let entries = if let Some(loose) = loose {
            match loose.fanouts.entry(fanout) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let mut entries = load()?;
                    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                    entry.insert(entries)
                }
            }
            .as_slice()
        } else {
            local = load()?;
            &local
        };
        let suffix = &hex[2..];
        let start = if sorted {
            entries.partition_point(|(name, _)| name.as_slice() < suffix)
        } else {
            0
        };
        for (name, kind) in &entries[start..] {
            if sorted && !name.starts_with(suffix) {
                break;
            }
            if name.len() != width * 2 - 2 || !name.starts_with(suffix) {
                continue;
            }
            let spelling = [&fanout[..], name].concat();
            if let Ok(oid) = Oid::from_hex(&spelling) {
                if !matches!(kind, Kind::File { .. }) {
                    return Err(Error::Malformed("non-regular loose object").into());
                }
                record(oid)?;
            }
        }
        if let Some(catalog) = catalog {
            if let Some(midx) = &catalog.midx {
                for oid in midx.with_prefix(db.kind, prefix, hex.len()) {
                    record(oid?)?;
                }
            }
            for slot in 0..catalog.slots.len() {
                if let Some(index) = catalog.index(slot)? {
                    for oid in index.with_prefix(prefix, hex.len()) {
                        record(oid?)?;
                    }
                }
            }
        }
        Ok(result)
    }

    pub(crate) fn peel(
        &mut self,
        mut oid: Oid,
        expected: Option<ObjectKind>,
    ) -> Result<(Oid, Object), Error> {
        let mut declared = None;
        let mut visited = BTreeSet::new();
        for depth in 0..=PEEL_LIMIT {
            if !visited.insert(oid) {
                return Err(Error::Malformed("tag or commit peeling cycle"));
            }
            let object = self.read(oid)?;
            if declared.is_some_and(|kind| object.kind != kind) {
                return Err(Error::Malformed("peeled object kind"));
            }
            if expected == Some(object.kind)
                || (expected.is_none() && object.kind != ObjectKind::Tag)
            {
                return Ok((oid, object));
            }
            if depth == PEEL_LIMIT {
                return Err(Error::Limit("object peeling depth"));
            }
            let mut lines = object.data.split(|&b| b == b'\n');
            let first = lines.next().ok_or(Error::Malformed("peeling header"))?;
            match (object.kind, expected) {
                (ObjectKind::Commit, Some(ObjectKind::Tree)) => {
                    let id = first
                        .strip_prefix(b"tree ")
                        .ok_or(Error::Malformed("commit tree header"))?;
                    oid = oid_from_hex(self.db.borrow().kind, id)?;
                    declared = Some(ObjectKind::Tree);
                }
                (ObjectKind::Tag, _) => {
                    let id = first
                        .strip_prefix(b"object ")
                        .ok_or(Error::Malformed("tag target header"))?;
                    oid = oid_from_hex(self.db.borrow().kind, id)?;
                    let kind = match lines.next() {
                        Some(b"type commit") => ObjectKind::Commit,
                        Some(b"type tree") => ObjectKind::Tree,
                        Some(b"type blob") => ObjectKind::Blob,
                        Some(b"type tag") => ObjectKind::Tag,
                        _ => return Err(Error::Malformed("tag type header")),
                    };
                    if lines
                        .next()
                        .and_then(|line| line.strip_prefix(b"tag "))
                        .is_none_or(<[u8]>::is_empty)
                    {
                        return Err(Error::Malformed("tag name header"));
                    }
                    declared = Some(kind);
                }
                (actual, Some(expected)) => return Err(Error::UnexpectedKind { expected, actual }),
                _ => return Err(Error::Malformed("peeling kind")),
            }
        }
        Err(Error::Limit("object peeling depth"))
    }
}

pub(crate) type PackInventory = BTreeMap<Vec<u8>, BTreeMap<Oid, u64>>;

enum CatalogError {
    Unavailable(&'static str),
    Store(Error),
}

impl From<Error> for CatalogError {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

impl From<CatalogError> for Error {
    fn from(error: CatalogError) -> Self {
        match error {
            CatalogError::Unavailable(context) => Self::Malformed(context),
            CatalogError::Store(error) => error,
        }
    }
}

struct Slot {
    idx_name: Vec<u8>,
    has_index: bool,
    index: Option<Index>,
    pack: Option<Pack>,
}

struct Catalog {
    pack_dir: Anchor,
    hash: HashKind,
    midx: Option<Midx>,
    slots: Vec<Slot>,
    index_budget: usize,
}

impl Catalog {
    fn open(objects: &Anchor, hash: HashKind) -> Result<Option<Self>, Error> {
        Self::open_with_midx(objects, hash, true)
    }

    fn open_with_midx(
        objects: &Anchor,
        hash: HashKind,
        use_midx: bool,
    ) -> Result<Option<Self>, Error> {
        if objects.lstat(b"pack")?.is_none() {
            return Ok(None);
        }
        let pack_dir = objects.sub(b"pack")?;
        if pack_dir
            .lstat(b"multi-pack-index.d/multi-pack-index-chain")?
            .is_some()
        {
            return Err(Error::Unsupported("incremental multi-pack-index"));
        }
        let midx = if use_midx {
            read_optional(&pack_dir, b"multi-pack-index", PACK_INDEX_LIMIT)?
                .map(|bytes| Midx::parse(hash, bytes, PACK_LIMIT))
                .transpose()?
        } else {
            None
        };
        let mut names = midx
            .as_ref()
            .map_or_else(Vec::new, |index| index.names.clone());
        let mut on_disk = BTreeMap::new();
        for (name, kind) in pack_dir.read_dir(b"")? {
            if valid_idx(&name, hash) {
                if !matches!(kind, Kind::File { .. }) {
                    return Err(Error::Malformed("non-regular pack index"));
                }
                on_disk.insert(name, ());
                if on_disk.len() > PACK_LIMIT {
                    return Err(Error::Limit("pack count"));
                }
            }
        }
        let mut slots = Vec::new();
        for name in names.drain(..) {
            if !valid_idx(&name, hash) {
                return Err(Error::Malformed("multi-pack-index pack name"));
            }
            let has_index = on_disk.remove(&name).is_some();
            slots.push(Slot {
                idx_name: name,
                has_index,
                index: None,
                pack: None,
            });
        }
        slots.extend(on_disk.into_keys().map(|idx_name| Slot {
            idx_name,
            has_index: true,
            index: None,
            pack: None,
        }));
        if slots.len() > PACK_LIMIT {
            return Err(Error::Limit("pack count"));
        }
        Ok(Some(Self {
            pack_dir,
            hash,
            midx,
            slots,
            index_budget: INDEX_BUDGET,
        }))
    }

    fn index(&mut self, slot: usize) -> Result<Option<&Index>, CatalogError> {
        let slot = self
            .slots
            .get_mut(slot)
            .ok_or(Error::Malformed("pack index slot"))?;
        if slot.has_index && slot.index.is_none() {
            let raw = read_optional(
                &self.pack_dir,
                &slot.idx_name,
                PACK_INDEX_LIMIT.min(self.index_budget),
            )?
            .ok_or(CatalogError::Unavailable("disappearing pack index"))?;
            self.index_budget -= raw.len();
            slot.index = Some(Index::parse(self.hash, raw)?);
        }
        Ok(slot.index.as_ref())
    }

    fn at(&mut self, slot: usize, offset: u64, oid: Option<Oid>) -> Result<Entry, CatalogError> {
        if let Some(index) = self.index(slot)? {
            let entry = index.at(offset)?;
            if oid.is_some() && entry.oid != oid {
                return Err(Error::Malformed("multi-pack-index does not match pack index").into());
            }
            Ok(entry)
        } else {
            Ok(Entry::from_offset(offset, oid))
        }
    }

    fn lookup(&mut self, oid: Oid) -> Result<Option<(usize, Entry)>, CatalogError> {
        if let Some((slot, offset)) = self.midx.as_ref().and_then(|midx| midx.find(oid)) {
            return Ok(Some((slot, self.at(slot, offset, Some(oid))?)));
        }
        for slot in 0..self.slots.len() {
            if let Some(index) = self.index(slot)?
                && let Some(entry) = index.find(oid)?
            {
                return Ok(Some((slot, entry)));
            }
        }
        Ok(None)
    }

    fn open_pack(&mut self, slot: usize) -> Result<&mut Pack, CatalogError> {
        let slot = self
            .slots
            .get_mut(slot)
            .ok_or(Error::Malformed("pack slot"))?;
        if slot.pack.is_none() {
            let name = pack_name(&slot.idx_name)?;
            let pack = Pack::open(&self.pack_dir, &name, self.hash, slot.index.as_ref());
            slot.pack = Some(match pack {
                Ok(pack) => pack,
                Err(Error::Filesystem(crate::Error::Io(error)))
                    if error.kind() == std::io::ErrorKind::NotFound =>
                {
                    return Err(CatalogError::Unavailable("missing indexed pack"));
                }
                Err(error) => return Err(error.into()),
            });
        }
        slot.pack
            .as_mut()
            .ok_or_else(|| Error::Malformed("pack slot").into())
    }

    fn read(&mut self, slot: usize, entry: Entry) -> Result<(pack::Kind, Vec<u8>), CatalogError> {
        Ok(self.open_pack(slot)?.read(entry)?)
    }
}

fn pack_name(index: &[u8]) -> Result<Vec<u8>, Error> {
    let base = index
        .strip_suffix(b".idx")
        .ok_or(Error::Malformed("pack index name"))?;
    Ok([base, b".pack"].concat())
}

#[cfg(test)]
mod tests {
    use std::{path::Path, process::Command};

    use super::*;

    fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut command = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                command.env_remove(name);
            }
        }
        let output = command
            .current_dir(root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("absent-global-config"))
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "-c",
                "gc.auto=0",
            ])
            .args(args)
            .output()?;
        assert!(output.status.success(), "{args:?}: {output:?}");
        Ok(output.stdout)
    }

    fn packed_commit(root: &Path, hash: &str) -> Result<String, Box<dyn std::error::Error>> {
        git(root, &["init", "-b", "main", "--object-format", hash])?;
        git(root, &["commit", "--allow-empty", "-qm", "first"])?;
        git(root, &["repack", "-ad"])?;
        Ok(String::from_utf8(git(root, &["rev-parse", "HEAD"])?)?
            .trim_end()
            .to_owned())
    }

    #[test]
    fn packed_read_reloads_after_git_retires_a_discovered_index_or_pack()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in ["sha1", "sha256"] {
            for preload_index in [false, true] {
                let fixture = tempfile::tempdir()?;
                let root = fixture.path();
                let old = packed_commit(root, hash)?;
                let oid = Oid::from_hex(old.as_bytes()).map_err(Error::from)?;
                let expected = git(root, &["cat-file", "commit", &old])?;

                let db = Repository::discover(root)?.object_database()?;
                let mut catalog = Catalog::open(&db.objects, db.kind)?.ok_or("missing catalog")?;
                assert_eq!(catalog.slots.len(), 1);
                let name = catalog.slots[0].idx_name.clone();
                if preload_index {
                    assert!(catalog.index(0).map_err(Error::from)?.is_some());
                }
                assert!(catalog.slots[0].pack.is_none());
                let mut reader = ReadSession::new(&db);
                reader.catalog = Some(Some(catalog));

                // Install the replacement before retiring the files in the
                // reader's snapshot, just as a concurrent Git repack would.
                git(root, &["commit", "--allow-empty", "-qm", "second"])?;
                git(root, &["repack", "-ad"])?;
                let packs = db.objects.sub(b"pack")?;
                assert!(packs.lstat(&name)?.is_none());
                assert!(packs.lstat(&pack_name(&name)?)?.is_none());
                assert_eq!(git(root, &["cat-file", "commit", &old])?, expected);
                assert_eq!(
                    reader.read(oid)?,
                    Object {
                        kind: ObjectKind::Commit,
                        data: expected
                    },
                    "{hash}, preloaded index = {preload_index}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn persistent_missing_midx_pack_and_malformed_pack_still_fail_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        for hash in ["sha1", "sha256"] {
            let fixture = tempfile::tempdir()?;
            let root = fixture.path();
            let oid = packed_commit(root, hash)?;
            let oid = Oid::from_hex(oid.as_bytes()).map_err(Error::from)?;
            git(root, &["multi-pack-index", "write"])?;

            let db = Repository::discover(root)?.object_database()?;
            let catalog = Catalog::open(&db.objects, db.kind)?.ok_or("missing catalog")?;
            let midx = catalog.midx.ok_or("missing MIDX")?;
            let (slot, _) = midx.find(oid).ok_or("commit absent from MIDX")?;
            let name = pack_name(&catalog.slots[slot].idx_name)?;
            let pack = root
                .join(".git/objects/pack")
                .join(std::str::from_utf8(&name)?);
            let mut bytes = std::fs::read(&pack)?;
            std::fs::rename(&pack, root.join("retired.pack"))?;

            let mut reader = ReadSession::new(&db);
            assert!(matches!(
                reader.read(oid),
                Err(Error::Malformed("missing indexed pack"))
            ));
            assert!(reader.catalog.is_none());

            bytes[0] ^= 1;
            std::fs::write(pack, bytes)?;
            assert!(matches!(
                reader.read(oid),
                Err(Error::Malformed("pack signature"))
            ));
            assert!(reader.catalog.is_some());
        }
        Ok(())
    }
}
