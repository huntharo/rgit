//! The file handle pins the published layer across lock-and-rename. Read into
//! immutable private pages so in-place truncation can only produce an I/O
//! error, never a fault through a mapped Rust slice.
use super::*;
use std::borrow::Cow;
use std::fs::File;
use std::sync::{Mutex, OnceLock};

// OIDs scatter adjacent commits across the file. Small reads keep a
// short page of history cheap. Once a group is hot, amortize the remaining
// system calls with one contiguous read. Each page keeps its first bytes.
const PAGE: usize = 1024;
const GROUP: usize = 256;
type Page = OnceLock<Box<[u8]>>;
struct Group {
    pages: Box<[Page]>,
    misses: Mutex<usize>,
    dense: Page,
}

pub(super) struct Pages {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    file: Mutex<File>,
    pub(super) len: usize,
    groups: Vec<OnceLock<Group>>,
}

impl Pages {
    pub(super) fn open(objects: &Anchor, path: &[u8]) -> Result<Option<Self>, Error> {
        let (file, meta) = match objects.open_read(path) {
            Ok(pair) => pair,
            Err(crate::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        if meta.len > MAX_FILE as u64 || meta.len > 1 << 38 {
            return Err(Error::Limit("commit-graph size"));
        }
        let len = meta.len as usize;
        let groups = (0..len.div_ceil(PAGE * GROUP))
            .map(|_| OnceLock::new())
            .collect();
        Ok(Some(Self {
            #[cfg(unix)]
            file,
            #[cfg(not(unix))]
            file: Mutex::new(file),
            len,
            groups,
        }))
    }

    #[inline]
    fn page(&self, index: usize, record_len: usize) -> Result<&[u8], Error> {
        let group = self.groups[index / GROUP].get_or_init(|| Group {
            pages: (0..GROUP).map(|_| Page::new()).collect(),
            misses: Mutex::new(0),
            dense: Page::new(),
        });
        let local = index % GROUP;
        if let Some(bytes) = group.dense.get() {
            return Ok(&bytes[local * PAGE..]);
        }
        if let Some(bytes) = group.pages[local].get() {
            return Ok(bytes);
        }
        self.miss(group, index, record_len)
    }

    #[cold]
    fn miss<'a>(
        &self,
        group: &'a Group,
        index: usize,
        record_len: usize,
    ) -> Result<&'a [u8], Error> {
        let local = index % GROUP;
        // Pack coverage can probe names on several threads. Recheck under
        // the read lock so a late sparse fill cannot race group promotion.
        let mut misses = group
            .misses
            .lock()
            .map_err(|_| Error::Malformed("commit-graph reader"))?;
        if let Some(bytes) = group.dense.get() {
            return Ok(&bytes[local * PAGE..]);
        }
        if let Some(bytes) = group.pages[local].get() {
            return Ok(bytes);
        }
        *misses += 1;
        // BIDX and GDA2 pack many more commits into a group than CDAT
        // and OIDL. Amortize their positional reads earlier in the walk.
        let threshold = if record_len == 4 {
            GROUP / 16
        } else {
            GROUP / 8
        };
        let dense = *misses > threshold;
        let (offset, size) = if dense {
            ((index - local) * PAGE, GROUP * PAGE)
        } else {
            (index * PAGE, PAGE)
        };
        let mut bytes = vec![0; size.min(self.len - offset)].into_boxed_slice();
        // Unix positional reads never move the shared file cursor. Pack
        // coverage workers can read disjoint fanout buckets concurrently.
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_exact_at(&self.file, &mut bytes, offset as u64);
        #[cfg(not(unix))]
        let read = {
            let mut file = self
                .file
                .lock()
                .map_err(|_| Error::Malformed("commit-graph reader"))?;
            crate::store::pack::file_read_exact_at(&mut file, &mut bytes, offset as u64)
        };
        // The range was valid at open. A short read here is a physical
        // failure, distinct from an invalid range in the graph directory.
        read?;
        if dense {
            // Preserve every byte observed before promotion, even if a
            // writer edited the file in place. Future lookups can now
            // borrow across page boundaries without a second indirection.
            for (dest, page) in bytes.chunks_mut(PAGE).zip(group.pages.iter()) {
                if let Some(original) = page.get() {
                    dest.copy_from_slice(original);
                }
            }
            let bytes = group.dense.get_or_init(|| bytes);
            Ok(&bytes[local * PAGE..])
        } else {
            Ok(group.pages[local].get_or_init(|| bytes))
        }
    }

    #[inline]
    pub(super) fn get(&self, range: Range<usize>) -> Result<Cow<'_, [u8]>, Error> {
        if range.end > self.len || range.start > range.end {
            return Err(Error::Malformed("commit-graph range"));
        }
        if range.is_empty() {
            return Ok(Cow::Borrowed(&[]));
        }
        let first = &self.page(range.start / PAGE, range.len())?[range.start % PAGE..];
        if range.len() <= first.len() {
            return Ok(Cow::Borrowed(&first[..range.len()]));
        }
        // Only records crossing an uncached boundary require a copy.
        let mut out = Vec::with_capacity(range.len());
        out.extend_from_slice(first);
        while out.len() < range.len() {
            let bytes = self.page((range.start + out.len()) / PAGE, range.len())?;
            out.extend_from_slice(&bytes[..bytes.len().min(range.len() - out.len())]);
        }
        Ok(Cow::Owned(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn small_windows_stay_sparse_and_hot_groups_preserve_their_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        for groups in [2, 4, 8] {
            let dir = tempfile::tempdir()?;
            let objects = Anchor::open(dir.path(), crate::fsx::Root::CommonDir)?;
            let file = dir.path().join("graph");
            let data: Vec<u8> = (0..PAGE * GROUP * groups + 7)
                .map(|n| (n % 251) as u8)
                .collect();
            std::fs::write(&file, &data)?;
            let pages = Pages::open(&objects, b"graph")?.ok_or("missing file")?;
            assert!(pages.groups.iter().all(|g| g.get().is_none()));
            let range = PAGE - 13..PAGE + 13;
            assert_eq!(*pages.get(range.clone())?, data[range]);
            let first = pages.groups[0].get().ok_or("missing group")?;
            assert_eq!(*first.misses.lock().map_err(|_| "misses")?, 2);
            std::fs::OpenOptions::new()
                .write(true)
                .open(&file)
                .and_then(|mut f| std::io::Write::write_all(&mut f, &[0xff; PAGE]))?;
            for i in 0..GROUP {
                let range = i * PAGE..i * PAGE + 16;
                assert_eq!(*pages.get(range.clone())?, data[range]);
            }
            assert!(first.dense.get().is_some());
            let span = pages.get(PAGE - 13..PAGE + 13)?;
            assert!(matches!(span, Cow::Borrowed(_)));
            assert_eq!(*span, data[PAGE - 13..PAGE + 13]);
            assert!(pages.groups[1..].iter().all(|g| g.get().is_none()));
            assert_eq!(
                *pages.get(data.len() - 12..data.len())?,
                data[data.len() - 12..]
            );
            assert!(pages.get(data.len() - 1..data.len() + 1).is_err());
            let fresh = Pages::open(&objects, b"graph")?.ok_or("missing graph")?;
            std::fs::File::create(&file)?.set_len(PAGE as u64)?;
            assert!(
                matches!(fresh.get(PAGE..PAGE+4), Err(Error::Io(e)) if e.kind()==std::io::ErrorKind::UnexpectedEof)
            );
        }
        Ok(())
    }
}
