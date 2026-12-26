//! Random access to physical images with bounded resident storage.
//! No filter runs during replay.
use super::*;
use std::{
    io::{Seek, SeekFrom},
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub(in crate::write) struct Images {
    offsets: BTreeMap<Oid, (u64, usize)>,
    // Avoid scratch I/O for small projections. Beyond this fixed allowance
    // all additional images go to the anonymous file.
    small: BTreeMap<Oid, Arc<Vec<u8>>>,
    retained: usize,
    reader: Option<Mutex<File>>,
    writer: Option<File>,
}

impl Images {
    // The verifier has already authenticated this image and charged
    // its capacity to the bounded fast-forward worker cache.
    pub(in crate::write) fn cache_verified(&mut self, id: Oid, data: Vec<u8>) {
        if !self.contains(id) {
            self.small.insert(id, Arc::new(data));
        }
    }

    /// Borrow images that the caller has hashed and keeps in memory anyway.
    pub(in crate::write) fn shared(images: &BTreeMap<Oid, Arc<Vec<u8>>>) -> Self {
        Self {
            small: images.clone(),
            ..Self::default()
        }
    }

    pub(super) fn cached(&self, id: Oid) -> Option<&[u8]> {
        self.small.get(&id).map(|data| data.as_slice())
    }

    pub(in crate::write) fn contains(&self, id: Oid) -> bool {
        self.small.contains_key(&id) || self.offsets.contains_key(&id)
    }

    pub(in crate::write) fn ids(&self) -> impl Iterator<Item = Oid> + '_ {
        self.small.keys().chain(self.offsets.keys()).copied()
    }

    pub(in crate::write) fn is_empty(&self) -> bool {
        self.small.is_empty() && self.offsets.is_empty()
    }

    fn verify(id: Oid, data: &[u8]) -> Result<(), Error> {
        if super::super::hash_object(id.kind(), crate::ObjectKind::Blob, data)?.oid() != id {
            return Err(WorkflowError::Malformed("checkout image hash").into());
        }
        Ok(())
    }

    pub(in crate::write) fn save(
        &mut self,
        git: &Anchor,
        id: Oid,
        data: &[u8],
    ) -> Result<(), Error> {
        if self.contains(id) {
            return Ok(());
        }
        if data.len() <= 4 * 1024 * 1024 - self.retained {
            self.retained += data.len();
            self.small.insert(id, Arc::new(data.to_vec()));
            return Ok(());
        }
        if self.writer.is_none() {
            let (writer, reader) = super::super::LockFile::spool(git)?;
            self.reader = Some(Mutex::new(reader));
            self.writer = Some(writer);
        }
        let writer = self
            .writer
            .as_mut()
            .ok_or(Error::Injected("missing image spool"))?;
        let offset = writer.stream_position()?;
        writer.write_all(data)?;
        self.offsets.insert(id, (offset, data.len()));
        Ok(())
    }

    pub(in crate::write) fn journal(
        mut file: File,
        hash: HashKind,
        end: u64,
        count: u64,
    ) -> Result<Self, Error> {
        let mut offsets = BTreeMap::new();
        while file.stream_position()? < end {
            let mut raw = [0; 32];
            let raw = &mut raw[..hash.byte_len()];
            file.read_exact(raw)?;
            let id = Oid::from_bytes(hash, raw)?;
            let mut len = [0; 4];
            file.read_exact(&mut len)?;
            let len = u32::from_be_bytes(len) as usize;
            let offset = file.stream_position()?;
            if len as u64 > end.saturating_sub(offset)
                || len > filter::OUTPUT_LIMIT
                || offsets.insert(id, (offset, len)).is_some()
            {
                return Err(WorkflowError::Malformed("checkout image record").into());
            }
            let mut data = vec![0; len];
            file.read_exact(&mut data)?;
            Self::verify(id, &data)?;
        }
        if offsets.len() as u64 != count {
            return Err(WorkflowError::Malformed("checkout image count").into());
        }
        Ok(Self {
            offsets,
            reader: Some(Mutex::new(file)),
            ..Self::default()
        })
    }

    pub(in crate::write) fn read(&self, id: Oid) -> Result<Vec<u8>, Error> {
        if let Some(data) = self.small.get(&id) {
            return Ok(data.to_vec());
        }
        let &(offset, len) = self
            .offsets
            .get(&id)
            .ok_or(WorkflowError::Malformed("missing checkout image"))?;
        let mut file = self
            .reader
            .as_ref()
            .ok_or(Error::Injected("missing image reader"))?
            .lock()
            .map_err(|_| Error::Injected("image reader poisoned"))?;
        file.seek(SeekFrom::Start(offset))?;
        let mut data = vec![0; len];
        file.read_exact(&mut data)?;
        drop(file);
        Self::verify(id, &data)?;
        Ok(data)
    }
}
