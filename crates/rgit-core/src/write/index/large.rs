//! Pack large unconverted worktree files through the existing quarantine.
//! Hash both passes, so a change between preflight and installation can
//! never make an index refer to bytes other than those that were staged.
use super::*;
use crate::store::{
    loose::Checksum,
    pack::{transfer, write::HEADER},
};
use crate::transport::quarantine::Quarantine;
use rgit_kernel::oid::{ObjectHeader, ObjectKind as Kind};
use std::io::Write;
use zlib_rs::{Deflate, DeflateFlush, Status};

fn digest(hash: crate::store::HashKind, size: usize) -> Result<Checksum, Error> {
    let mut digest = Checksum::new(hash);
    digest.update(
        &ObjectHeader {
            kind: Kind::Blob,
            size,
        }
        .encode()?,
    );
    Ok(digest)
}

pub(super) fn preflight(
    mut file: fs::File,
    path: &[u8],
    before: Meta,
    hash: crate::store::HashKind,
) -> Result<(ObjectId, Stat, bool), Error> {
    let size =
        usize::try_from(before.len).map_err(|_| Error::UnsupportedCapability("large file size"))?;
    let mut digest = digest(hash, size)?;
    let mut buf = vec![0; 64 * 1024];
    let mut total = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
        total += n;
        if total > size {
            break;
        }
    }
    let after = file.metadata()?;
    if total != size || !unchanged_since(&before, &after) {
        return Err(refuse(AddRefusal::ChangedWhileReading(path.to_vec())));
    }
    Ok((
        digest.finish()?.into(),
        stat_of(&after)?,
        executable(&after),
    ))
}

fn transport(error: crate::transport::Error) -> Error {
    Error::Other(Box::new(error))
}

pub(super) fn install(common: &Anchor, wt: &Anchor, blobs: &[&StagedBlob]) -> Result<(), Error> {
    let Some(first) = blobs.first() else {
        return Ok(());
    };
    let objects = common.sub(b"objects")?;
    let stage = Quarantine::new(&objects).map_err(transport)?;
    let mut file = stage.create_pack().map_err(transport)?;
    let mut pack = Checksum::new(first.id.kind());
    let mut write = |bytes: &[u8]| -> Result<(), Error> {
        file.write_all(bytes)?;
        pack.update(bytes);
        Ok(())
    };
    write(HEADER)?;
    write(
        &u32::try_from(blobs.len())
            .map_err(|_| Error::UnsupportedCapability("pack object count"))?
            .to_be_bytes(),
    )?;
    let mut entries = BTreeMap::new();
    let mut input = vec![0; 64 * 1024];
    let mut output = vec![0; 64 * 1024];
    let mut start = rgit_kernel::pack::HEADER_LEN;
    for blob in blobs {
        let changed = || refuse(AddRefusal::ChangedWhileReading(blob.path.clone()));
        let before = wt.lstat(&blob.path)?.ok_or_else(changed)?;
        let size = usize::try_from(before.len).map_err(|_| changed())?;
        let mut source = open_regular(wt, &blob.path, before)?;
        let mut id = digest(blob.id.kind(), size)?;
        let mut header = Vec::new();
        transfer::full_object_header(&mut header, Kind::Blob, size);
        let mut crc = crc32fast::Hasher::new();
        crc.update(&header);
        write(&header)?;
        let mut z = Deflate::new(1, true, 15);
        let mut left = size;
        loop {
            let n = left.min(input.len());
            source.read_exact(&mut input[..n])?;
            left -= n;
            id.update(&input[..n]);
            let mut bytes = &input[..n];
            let flush = if left == 0 {
                DeflateFlush::Finish
            } else {
                DeflateFlush::NoFlush
            };
            loop {
                let (i, o) = (z.total_in(), z.total_out());
                let status = z
                    .compress(bytes, &mut output, flush)
                    .map_err(|e| crate::inspection::store_corrupt(e.as_str()))?;
                let consumed = (z.total_in() - i) as usize;
                let produced = (z.total_out() - o) as usize;
                bytes = &bytes[consumed..];
                write(&output[..produced])?;
                crc.update(&output[..produced]);
                if status == Status::StreamEnd || (bytes.is_empty() && left != 0) {
                    break;
                }
                if consumed == 0 && produced == 0 {
                    return Err(crate::inspection::store_corrupt(
                        "incomplete large blob compression",
                    ));
                }
            }
            if left == 0 {
                break;
            }
        }
        if !unchanged_since(&before, &source.metadata()?) || id.finish()? != blob.id.oid() {
            return Err(changed());
        }
        entries.insert(blob.id.oid(), (start, crc.finalize()));
        start += header.len() as u64 + z.total_out();
    }
    let hash = pack.finish()?;
    file.write_all(hash.as_bytes())?;
    crate::fsx::sync_file(&file, crate::fsx::FsyncComponent::Pack)?;
    drop(file);
    stage
        .stage_index(&transfer::encode_index(hash, &entries)?)
        .map_err(transport)?;
    if objects.mkdir(b"pack")? {
        objects.sync_component(crate::fsx::FsyncComponent::Pack)?;
    }
    stage.install(hash).map_err(transport)
}
