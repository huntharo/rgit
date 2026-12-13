//! OWNER: WP1. Durable loose object storage.
//!
//! Objects are written like C Git's loose object store: zlib-compressed
//! `<kind> <size>\0<data>` under `objects/<xx>/<rest>`. Content goes to an
//! exclusively created temporary file in the destination fan-out directory,
//! is synced, made read-only, then published with a hard link that never
//! replaces an existing object (or, where links are unsupported, an atomic
//! no-replace rename; with neither, the write is refused). The fan-out
//! directory is synced before returning, so an object is durable before any
//! index or reference names it. An entry already present under the object's
//! name counts as the object only after its content is inflated and hashed.
//!
//! Loose and packed reads use the native anchored object store. Alternate
//! object directories are refused.

use super::sharing::Sharing;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use rgit_kernel::oid::{self, HashKind, ObjectHeader};
use zlib_rs::{Deflate, DeflateFlush, Inflate, InflateFlush, Status};

use crate::fsx::{Anchor, Kind, Root};
use crate::inspection::{hash_chunks, store_corrupt};
use crate::{Error, ObjectId, ObjectKind, Repository};

impl Repository {
    /// Store `data` as a blob, returning its ID in the repository's hash.
    /// The object file and its directory are synced before returning.
    pub fn write_blob(&self, data: &[u8]) -> Result<ObjectId, Error> {
        self.write_loose_object(ObjectKind::Blob, data)
    }

    /// Store an object of any kind durably and return its ID. An object that
    /// already exists is not rewritten; an existing loose copy is verified
    /// and synced so the caller may rely on it being durable.
    pub(crate) fn write_loose_object(
        &self,
        kind: ObjectKind,
        data: &[u8],
    ) -> Result<ObjectId, Error> {
        let common = self.common_anchor()?;
        check_object_store(&common)?;
        self.write_loose_object_at(&common, kind, data)
    }

    /// [`Self::write_loose_object`] relative to an already opened common
    /// Git directory anchor. Every path below `common` is resolved through
    /// descriptors without following symlinks.
    pub(crate) fn write_loose_object_at(
        &self,
        common: &Anchor,
        kind: ObjectKind,
        data: &[u8],
    ) -> Result<ObjectId, Error> {
        install_shared(
            common,
            self.object_hash(),
            kind,
            data,
            Sharing::configured(&self.inner)?,
        )
    }
}

pub(super) fn install_object(
    common: &Anchor,
    hash: HashKind,
    kind: ObjectKind,
    data: &[u8],
) -> Result<ObjectId, Error> {
    install_shared(common, hash, kind, data, None)
}

pub(super) fn install_shared(
    common: &Anchor,
    hash: HashKind,
    kind: ObjectKind,
    data: &[u8],
    sharing: Option<Sharing>,
) -> Result<ObjectId, Error> {
    let id = hash_object(hash, kind, data)?;
    let objects = common.sub(b"objects")?;
    if existing_loose(&objects, &id)? {
        return Ok(id);
    }
    if !id.is_empty_tree() {
        match crate::store::odb::ObjectDatabase::open(common, hash)?.read(id.oid()) {
            Ok(_) => return Ok(id), // Packed objects are already durable.
            Err(crate::store::Error::MissingObject(_)) => {}
            Err(error) => return Err(error.into()),
        }
    }
    install_loose(common, &objects, id, kind, data, sharing)
}

/// Materialize an object whose ID and bytes were verified in quarantine.
pub(crate) fn materialize_verified(
    common: &Anchor,
    objects: &Anchor,
    id: ObjectId,
    kind: ObjectKind,
    data: &[u8],
) -> Result<(), Error> {
    if !existing_loose(objects, &id)? {
        install_loose(common, objects, id, kind, data, None)?;
    }
    Ok(())
}

fn install_loose(
    common: &Anchor,
    objects: &Anchor,
    id: ObjectId,
    kind: ObjectKind,
    data: &[u8],
    sharing: Option<Sharing>,
) -> Result<ObjectId, Error> {
    let (fanout, name) = loose_names(&id)?;
    super::failpoint("object.before-fanout")?;
    let created = objects.mkdir(&fanout)?;
    let fan = objects.sub(&fanout)?;
    if created {
        #[cfg(unix)]
        if let Some(policy) = sharing {
            fan.adjust_directory_mode(|mode| policy.mode(mode, true))?;
        }
        objects.sync()?;
    }
    let temporary = write_temporary(&fan, kind, data, sharing)?;
    let published = publish(&fan, &temporary, &name, &id);
    // Remove only our own temporary file (absent after a rename). A
    // competitor's entry at the object name is never touched.
    let removed = match fan.unlink(&temporary) {
        Err(Error::Io(error)) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(Error::Io(error))
        }
        _ => Ok(()),
    };
    published?;
    removed?;
    fan.sync()?;
    same_entry(common, &fan, &id)?;
    Ok(id)
}

impl Repository {
    pub(crate) fn object_is_present_at(
        &self,
        common: &Anchor,
        id: ObjectId,
    ) -> Result<bool, Error> {
        match self.read_object_at(common, id) {
            Ok(_) => Ok(true),
            Err(Error::MissingObject(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn read_object_at(
        &self,
        common: &Anchor,
        id: ObjectId,
    ) -> Result<crate::store::odb::Object, Error> {
        Ok(crate::store::odb::ObjectDatabase::open(common, self.object_hash())?.read(id.oid())?)
    }

    /// Anchor on the common Git directory (objects, shared refs, info/).
    pub(crate) fn common_anchor(&self) -> Result<Anchor, Error> {
        Anchor::open(self.inner.common_dir(), Root::CommonDir)
    }

    /// Anchor on the per-worktree Git directory (HEAD, index, worktree refs).
    pub(crate) fn git_dir_anchor(&self) -> Result<Anchor, Error> {
        Anchor::open(self.inner.git_dir(), Root::GitDir)
    }

    /// Anchor on the worktree root; bare repositories have none.
    pub(crate) fn worktree_anchor(&self) -> Result<Anchor, Error> {
        let root = self
            .inner
            .work_dir()
            .ok_or(Error::UnsupportedCapability("worktree required"))?;
        Anchor::open(root, Root::Worktree)
    }
}

fn object_header(kind: ObjectKind, size: usize) -> ObjectHeader {
    ObjectHeader {
        kind: kind.kernel(),
        size,
    }
}

pub(crate) fn hash_object(
    hash: HashKind,
    kind: ObjectKind,
    data: &[u8],
) -> Result<ObjectId, Error> {
    hash_chunks(hash, &[&object_header(kind, data.len()).encode()?, data])
}
/// `(xx, rest)` of a loose object's name.
fn loose_names(id: &ObjectId) -> Result<(Vec<u8>, Vec<u8>), Error> {
    let hex = id.oid().to_hex()?;
    Ok((hex[..2].to_vec(), hex[2..].to_vec()))
}

fn loose_rel(id: &ObjectId) -> Result<Vec<u8>, Error> {
    let (fanout, name) = loose_names(id)?;
    Ok([fanout, b"/".to_vec(), name].concat())
}

/// If a loose copy of `id` exists below `objects`, verify and sync it and
/// return `true`. A symlinked or special entry (or fan-out) is refused.
pub(super) fn existing_loose(objects: &Anchor, id: &ObjectId) -> Result<bool, Error> {
    let rel = loose_rel(id)?;
    match objects.lstat(&rel)? {
        None => Ok(false),
        Some(meta) if matches!(meta.kind, Kind::File { .. }) => {
            // Another writer may have published it without syncing yet.
            sync_read_only(&verify_loose_object(objects, &rel, id)?)?;
            objects.sub(&loose_names(id)?.0)?.sync()?;
            Ok(true)
        }
        Some(_) => Err(Error::UnsupportedCapability(
            "symlink or special loose object file",
        )),
    }
}

/// After publication, the object name reached by a fresh no-follow walk from
/// the common directory must be the entry under the held fan-out descriptor.
/// Otherwise `objects/` or `objects/xx` was replaced during the write and
/// the object may not be where readers look; refuse rather than report it.
fn same_entry(common: &Anchor, fan: &Anchor, id: &ObjectId) -> Result<(), Error> {
    let (_, name) = loose_names(id)?;
    let held = fan.lstat(&name)?.map(|meta| meta.id);
    let walked = [b"objects/".to_vec(), loose_rel(id)?].concat();
    let fresh = common.lstat(&walked).ok().flatten().map(|meta| meta.id);
    if held.is_some() && held == fresh {
        Ok(())
    } else {
        Err(Error::UnsupportedCapability(
            "object directory was replaced while the object was written",
        ))
    }
}

/// Flush a file another writer created, through our read-only handle. On
/// Windows `FlushFileBuffers` needs a writable handle (loose objects are
/// read-only), so, as before this change, durability there relies on the
/// writer that created it.
pub(crate) fn sync_read_only(file: &File) -> Result<(), Error> {
    #[cfg(unix)]
    file.sync_all()?;
    #[cfg(not(unix))]
    let _ = file;
    Ok(())
}

/// Open the loose copy of `id` below `objects`, or `None` if there is none
/// (it may be packed). The entry must be a regular file, both on the no-follow
/// `lstat` and on the opened (non-blocking) handle.
fn open_loose(objects: &Anchor, id: &ObjectId) -> Result<Option<File>, Error> {
    let special = || Error::UnsupportedCapability("symlink or special loose object file");
    let rel = loose_rel(id)?;
    match objects.lstat(&rel)? {
        None => return Ok(None),
        Some(meta) if matches!(meta.kind, Kind::File { .. }) => {}
        Some(_) => return Err(special()),
    }
    super::failpoint("object.before-read")?;
    match objects.open_read(&rel) {
        Ok((file, _)) => Ok(Some(file)),
        Err(Error::UnsupportedCapability(_)) => Err(special()),
        // Swapped meanwhile: removed (for example packed by gc) is looked up
        // as packed; a symlink (ELOOP) or other non-file is refused.
        Err(error) => match objects.lstat(&rel)? {
            None => Ok(None),
            Some(meta) if !matches!(meta.kind, Kind::File { .. }) => Err(special()),
            Some(_) => Err(error),
        },
    }
}

fn corrupt_loose() -> Error {
    store_corrupt("a loose object file is not a valid object")
}

struct LooseReader {
    reader: BufReader<File>,
    inflate: Inflate,
    finished: bool,
}

impl LooseReader {
    fn new(file: File) -> Self {
        Self {
            reader: BufReader::new(file),
            inflate: Inflate::new(true, 15),
            finished: false,
        }
    }

    fn read(&mut self, output: &mut [u8]) -> Result<usize, Error> {
        while !self.finished {
            let input = self.reader.fill_buf()?;
            let before_in = self.inflate.total_in();
            let before_out = self.inflate.total_out();
            let status = self
                .inflate
                .decompress(input, output, InflateFlush::NoFlush)
                .map_err(crate::store::Error::Inflate)?;
            let consumed = (self.inflate.total_in() - before_in) as usize;
            let written = (self.inflate.total_out() - before_out) as usize;
            self.reader.consume(consumed);
            if status == Status::StreamEnd {
                self.finished = true;
                if !self.reader.fill_buf()?.is_empty() {
                    return Err(corrupt_loose());
                }
            } else if consumed == 0 && written == 0 {
                return Err(corrupt_loose());
            }
            if written != 0 {
                return Ok(written);
            }
        }
        Ok(0)
    }
}

/// Kind and size of the loose copy of `id`, from its header only.
pub(super) fn loose_header(
    objects: &Anchor,
    id: &ObjectId,
) -> Result<Option<(ObjectKind, u64)>, Error> {
    let Some(file) = open_loose(objects, id)? else {
        return Ok(None);
    };
    let mut reader = LooseReader::new(file);
    let mut head = [0; 64];
    let mut len = 0;
    while len < head.len() {
        let read = reader.read(&mut head[len..])?;
        len += read;
        if read == 0 || head[..len].contains(&0) {
            break;
        }
    }
    let (header, _) = ObjectHeader::parse(&head[..len])?;
    Ok(Some((header.kind.into(), header.size as u64)))
}

pub(crate) fn read_inspection_loose(
    objects: &Anchor,
    id: &ObjectId,
) -> Result<Option<(ObjectKind, Vec<u8>)>, Error> {
    let Some(file) = open_loose(objects, id)? else {
        return Ok(None);
    };
    let mut reader = LooseReader::new(file);
    let mut chunk = vec![0; 64 * 1024];
    let mut inflated = Vec::new();
    let mut expected = None;
    loop {
        let written = reader.read(&mut chunk)?;
        if written == 0 {
            break;
        }
        inflated.extend_from_slice(&chunk[..written]);
        if expected.is_none() && (inflated.contains(&0) || inflated.len() >= 64) {
            let (header, offset) = ObjectHeader::parse(&inflated)?;
            expected = header.size.checked_add(offset);
            if expected.is_none() {
                return Err(corrupt_loose());
            }
        }
        if expected.is_some_and(|size| inflated.len() > size) {
            return Err(corrupt_loose());
        }
    }
    let (header, payload) = oid::parse_loose(&inflated)?;
    let header_len = inflated.len() - payload.len();
    if hash_chunks(id.kind(), &[&inflated])? != *id {
        return Err(corrupt_loose());
    }
    inflated.drain(..header_len);
    Ok(Some((header.kind.into(), inflated)))
}

/// Check object directory capabilities before a write workflow begins.
pub(crate) fn check_object_store(common: &Anchor) -> Result<(), Error> {
    let special = || Error::UnsupportedCapability("symlink or special pack or alternates file");
    match common.lstat(b"objects/pack")? {
        None => {}
        Some(meta) if meta.kind == Kind::Dir => {
            for (name, kind) in common.read_dir(b"objects/pack")? {
                let packed = [&b".idx"[..], b".pack", b".rev", b".mtimes"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
                    || name.starts_with(b"multi-pack-index");
                if packed && !matches!(kind, Kind::File { .. }) {
                    return Err(special());
                }
            }
        }
        Some(_) => return Err(special()),
    }
    match common.lstat(b"objects/info/alternates")? {
        None => Ok(()),
        // Alternates are read-only object sources. Validate the whole
        // reachable chain before the first write so a malformed or special
        // nested file refuses the workflow instead of failing mid-way.
        Some(meta) if matches!(meta.kind, Kind::File { .. }) => {
            crate::store::alternates::load(&common.sub(b"objects")?)
                .map(drop)
                .map_err(|error| match error {
                    crate::store::Error::Unsupported(_) => special(),
                    error => error.into(),
                })
        }
        Some(_) => Err(special()),
    }
}

/// Unique-per-process temporary names; `create_new` guarantees exclusivity.
pub(crate) fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0);
    format!(
        "{}-{}-{:x}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        nanos
    )
}

/// Write the compressed object to a fresh temporary file in `fan`, synced
/// and read-only; returns its name. The file is removed on any failure.
fn write_temporary(
    fan: &Anchor,
    kind: ObjectKind,
    data: &[u8],
    sharing: Option<Sharing>,
) -> Result<Vec<u8>, Error> {
    let mut attempts = 0;
    let (name, file) = loop {
        let name = format!("tmp_obj_{}", unique_suffix()).into_bytes();
        #[cfg(unix)]
        let initial = sharing.map_or(0o644, |policy| policy.mode(0o644, false) & 0o644);
        #[cfg(not(unix))]
        let initial = 0o644;
        match fan.create_new(&name, initial) {
            Ok(file) => break (name, file),
            Err(Error::AlreadyExists(_)) if attempts < 8 => attempts += 1,
            Err(error) => return Err(error),
        }
    };
    let result = (|| -> Result<(), Error> {
        let mut file = file;
        let header = object_header(kind, data.len()).encode()?;
        compress_object(&mut file, &header, data)?;
        set_read_only(&file, sharing)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fan.unlink(&name);
        return Err(error);
    }
    Ok(name)
}

pub(crate) fn compress_object(
    file: &mut impl Write,
    header: &[u8],
    data: &[u8],
) -> Result<(), Error> {
    compress_at(file, header, data, 1)
}

pub(crate) fn compress_at(
    file: &mut impl Write,
    header: &[u8],
    data: &[u8],
    level: u8,
) -> Result<(), Error> {
    let mut deflate = Deflate::new(level.into(), true, 15);
    let mut output = vec![0; 64 * 1024];
    for (mut input, flush) in [
        (header, DeflateFlush::NoFlush),
        (data, DeflateFlush::Finish),
    ] {
        loop {
            let before_in = deflate.total_in();
            let before_out = deflate.total_out();
            let status = deflate
                .compress(input, &mut output, flush)
                .map_err(|error| store_corrupt(error.as_str()))?;
            let read = (deflate.total_in() - before_in) as usize;
            let written = (deflate.total_out() - before_out) as usize;
            file.write_all(&output[..written])?;
            input = &input[read..];
            if status == Status::StreamEnd || (input.is_empty() && flush == DeflateFlush::NoFlush) {
                break;
            }
            if read == 0 && written == 0 {
                return Err(store_corrupt("incomplete zlib object write"));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn set_read_only(file: &File, sharing: Option<Sharing>) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(policy) = sharing {
        return policy.adjust_file(file, true);
    }
    let read = file.metadata()?.permissions().mode() & 0o444;
    file.set_permissions(std::fs::Permissions::from_mode(read))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_read_only(file: &File, _sharing: Option<Sharing>) -> Result<(), Error> {
    let mut permissions = file.metadata()?.permissions();
    permissions.set_readonly(true);
    file.set_permissions(permissions)?;
    Ok(())
}

/// Publish without ever replacing an existing object. Like C Git, prefer a
/// hard link (fails if the name exists). Where links fail, use an atomic
/// no-replace rename; where that is unsupported too, refuse. An entry that
/// already holds the name is accepted only if it inflates to this object.
fn publish(fan: &Anchor, temporary: &[u8], name: &[u8], id: &ObjectId) -> Result<(), Error> {
    super::failpoint("object.before-publish")?;
    let existing = || -> Result<(), Error> { sync_read_only(&verify_loose_object(fan, name, id)?) };
    match fan.hard_link(temporary, name) {
        Ok(()) => Ok(()),
        Err(Error::AlreadyExists(_)) => existing(),
        Err(_) => match fan.rename_noreplace(temporary, name) {
            Ok(()) => Ok(()),
            Err(Error::AlreadyExists(_)) => existing(),
            Err(Error::UnsupportedCapability(_)) => Err(Error::UnsupportedCapability(
                "publishing loose objects needs hard links or an atomic no-replace rename",
            )),
            Err(error) => Err(error),
        },
    }
}

/// Verify that the loose object file `rel` below `anchor` is a regular file
/// whose zlib stream inflates to a well-formed object hashing to `id`,
/// without following a symlink, blocking on a FIFO or buffering the inflated
/// content. Returns the verified handle (for syncing).
pub(super) fn verify_loose_object(
    anchor: &Anchor,
    rel: &[u8],
    id: &ObjectId,
) -> Result<File, Error> {
    use sha2::{Digest, Sha256};

    let (file, _) = anchor.open_read(rel)?;
    let mut reader = LooseReader::new(file);
    let mut sha1 = (id.kind() == HashKind::Sha1).then(sha1dc::Hasher::new);
    let mut sha256 = (id.kind() == HashKind::Sha256).then(Sha256::new);
    let mut chunk = vec![0; 64 * 1024];
    let mut prefix = Vec::new();
    let mut total = 0usize;
    let mut expected = None;
    loop {
        let written = reader.read(&mut chunk)?;
        if written == 0 {
            break;
        }
        total = total.checked_add(written).ok_or_else(corrupt_loose)?;
        let bytes = &chunk[..written];
        if expected.is_none() {
            prefix.extend_from_slice(&bytes[..bytes.len().min(64 - prefix.len())]);
            if prefix.contains(&0) || prefix.len() == 64 {
                let (header, offset) = ObjectHeader::parse(&prefix)?;
                expected = Some(header.size.checked_add(offset).ok_or_else(corrupt_loose)?);
            }
        }
        if expected.is_some_and(|size| total > size) {
            return Err(corrupt_loose());
        }
        if let Some(sha1) = &mut sha1 {
            sha1.update(bytes);
        }
        if let Some(sha256) = &mut sha256 {
            sha256.update(bytes);
        }
    }
    let actual = match (sha1, sha256) {
        (Some(hash), _) => ObjectId::Sha1(
            *hash
                .finalize()
                .map_err(|_| crate::store::Error::Collision)?
                .as_bytes(),
        ),
        (_, Some(hash)) => ObjectId::Sha256(hash.finalize().into()),
        _ => return Err(corrupt_loose()),
    };
    if expected != Some(total) || actual != *id {
        return Err(corrupt_loose());
    }
    Ok(reader.reader.into_inner())
}
