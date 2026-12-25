//! A private mapped snapshot of a held file. Mapping the live descriptor
//! directly would expose validated slices to writes and SIGBUS on truncation.
use std::{
    fs::File,
    io::{self, Read},
    ops::Deref,
    ptr::NonNull,
};

pub struct Snapshot {
    start: NonNull<u8>,
    len: usize,
}

// SAFETY: The mapping is exclusively owned and immutable after construction.
unsafe impl Send for Snapshot {}
// SAFETY: Shared access exposes only initialized immutable bytes.
unsafe impl Sync for Snapshot {}

impl Snapshot {
    pub fn read(mut file: File, len: usize) -> io::Result<Self> {
        if len == 0 || len > isize::MAX as usize {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // SAFETY: No fixed address, file or shared mapping. On success the
        // kernel supplies len zero-initialized bytes owned by this instance.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(start) = NonNull::new(raw.cast()) else {
            // SAFETY: Release the successful but unusable null mapping.
            unsafe { libc::munmap(raw, len) };
            return Err(io::ErrorKind::OutOfMemory.into());
        };
        let snapshot = Self { start, len };
        // SAFETY: The mapping is live, writable and has no other references.
        file.read_exact(unsafe { std::slice::from_raw_parts_mut(start.as_ptr(), len) })?;
        Ok(snapshot)
    }
}

impl Deref for Snapshot {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: No writer exists and self keeps the allocation alive.
        unsafe { std::slice::from_raw_parts(self.start.as_ptr(), self.len) }
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        // SAFETY: This is the original address and size, with no live borrows.
        unsafe { libc::munmap(self.start.as_ptr().cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::Snapshot;
    use std::io::{self, Seek, Write};

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn snapshot_survives_source_truncation() -> io::Result<()> {
        assert_send_sync::<Snapshot>();
        let path = std::env::temp_dir().join(format!("rgit-snapshot-{}", std::process::id()));
        let mut file = std::fs::File::create_new(&path)?;
        std::fs::remove_file(path)?;
        file.write_all(&[17; 8192])?;
        file.rewind()?;
        let copy = Snapshot::read(file.try_clone()?, 8192)?;
        file.set_len(0)?;
        assert_eq!(&*copy, &[17; 8192]);
        Ok(())
    }

    #[test]
    fn snapshot_rejects_invalid_lengths_and_short_files_and_isolates_overwrites() -> io::Result<()>
    {
        let path = std::env::temp_dir().join(format!(
            "rgit-snapshot-edge-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let mut file = std::fs::File::create_new(&path)?;
        std::fs::remove_file(path)?;
        file.write_all(&[42; 512])?;
        file.rewind()?;

        // Zero and > isize::MAX lengths fail with InvalidData.
        assert_eq!(
            Snapshot::read(file.try_clone()?, 0).err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        assert_eq!(
            Snapshot::read(file.try_clone()?, (isize::MAX as usize) + 1)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );

        // Requesting more bytes than present returns UnexpectedEof.
        file.rewind()?;
        assert_eq!(
            Snapshot::read(file.try_clone()?, 1024)
                .err()
                .map(|e| e.kind()),
            Some(io::ErrorKind::UnexpectedEof)
        );

        // Overwriting the live file after Snapshot::read does not mutate the snapshot bytes.
        file.rewind()?;
        let snap = Snapshot::read(file.try_clone()?, 512)?;
        file.rewind()?;
        file.write_all(&[99; 512])?;
        assert_eq!(&*snap, &[42; 512]);
        Ok(())
    }
}
