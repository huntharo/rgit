//! Git's TREE extension, for index writers. A directory is identified by
//! parent and native name, never by its object ID (siblings may be identical).
//! Children follow their parent in the arena, so validation and repair can
//! run bottom-up without recursion, including on untrusted index images.
use super::{EntryRef, IndexView};
use crate::{Error, HashKind, ObjectId};
use std::{collections::BTreeMap, io::Write, ops::Range};

#[derive(Default)]
pub(crate) struct Directory {
    pub(crate) children: BTreeMap<Vec<u8>, usize>,
    pub(crate) cached: Option<(usize, ObjectId)>,
    pub(crate) rows: Range<usize>,
    pub(crate) prefix_len: usize,
}

pub(crate) struct Cache {
    pub(crate) dirs: Vec<Directory>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            dirs: vec![Directory::default()],
        }
    }
}

impl Cache {
    /// Borrow the checked framing from the read-side decoder. Node indices
    /// remain in preorder until a missing directory is first encountered.
    pub(crate) fn read(index: &IndexView, hash: HashKind) -> Option<Self> {
        let data = index.extension(b"TREE")?;
        // A zero trailer has not authenticated the association with the rows.
        if !index.can_refresh() {
            return None;
        }
        let tree = crate::status::cache_tree::CacheTree::parse(data, hash)?;
        let mut dirs = Vec::with_capacity(tree.nodes.len());
        for (i, node) in tree.nodes.iter().enumerate() {
            dirs.push(Directory {
                cached: node.valid,
                children: tree
                    .children(i)
                    .map(|(name, n)| (name.to_vec(), n))
                    .collect(),
                ..Directory::default()
            });
        }
        Some(Self { dirs })
    }

    fn child(&mut self, parent: usize, name: &[u8]) -> usize {
        if let Some(&next) = self.dirs[parent].children.get(name) {
            return next;
        }
        let next = self.dirs.len();
        self.dirs.push(Directory::default());
        self.dirs[parent].children.insert(name.to_vec(), next);
        next
    }

    /// Invalidate ancestors and detach a directory replaced by this file.
    /// Explicit empty subtrees have no rows to expose that collision.
    pub(crate) fn invalidate(&mut self, path: &[u8]) {
        let mut parts = path.split(|&c| c == b'/');
        let Some(leaf) = parts.next_back() else {
            return;
        };
        let mut current = 0;
        self.dirs[current].cached = None;
        for name in parts {
            let Some(&child) = self.dirs[current].children.get(name) else {
                return;
            };
            current = child;
            self.dirs[current].cached = None;
        }
        self.dirs[current].children.remove(leaf);
    }

    /// Bind ranges to the sorted rows, independently of the extension's
    /// entry counts. An invalid child also invalidates every ancestor.
    pub(crate) fn bind<'a>(&mut self, entries: impl Iterator<Item = EntryRef<'a>>) {
        let mut stack: Vec<(&'a [u8], usize)> = Vec::new();
        let mut current = 0;
        let mut count = 0;
        for (i, row) in entries.enumerate() {
            let path = row.path;
            let dir = path
                .iter()
                .rposition(|&b| b == b'/')
                .map_or(&[][..], |j| &path[..=j]);
            if stack.last().map_or(&[][..], |&(open, _)| open) != dir {
                while let Some(&(open, _)) = stack.last() {
                    if dir.starts_with(open) {
                        break;
                    }
                    stack.pop();
                }
                let mut offset = stack.last().map_or(0, |&(open, _)| open.len());
                current = stack.last().map_or(0, |&(_, id)| id);
                if offset < dir.len() {
                    for name in dir[offset..]
                        .split(|&b| b == b'/')
                        .filter(|part| !part.is_empty())
                    {
                        current = self.child(current, name);
                        offset += name.len() + 1;
                        let node = &mut self.dirs[current];
                        node.prefix_len = offset;
                        if node.rows.is_empty() {
                            node.rows.start = i;
                        }
                        node.rows.end = i + 1;
                        stack.push((&dir[..offset], current));
                    }
                }
            }
            self.dirs[current].rows.end = i + 1;
            if row.stage != 0 || row.intent_to_add {
                self.dirs[current].cached = None;
            }
            count = i + 1;
        }
        self.dirs[0].rows = 0..count;
        for i in (0..self.dirs.len()).rev() {
            // Only the direct parent sees the end of a run of sibling
            // files. Propagate that end to every enclosing directory.
            let end = self.dirs[i]
                .children
                .values()
                .map(|&c| self.dirs[c].rows.end)
                .max()
                .unwrap_or(0);
            self.dirs[i].rows.end = self.dirs[i].rows.end.max(end);
            let node = &self.dirs[i];
            if node.cached.is_some_and(|(n, _)| n != node.rows.len())
                || node
                    .children
                    .values()
                    .any(|&child| self.dirs[child].cached.is_none())
            {
                self.dirs[i].cached = None;
            }
        }
    }

    /// Use exact directory IDs from an authenticated tree walk. Counts are
    /// computed from the resulting index, never inferred from child counts.
    pub(crate) fn prime(
        hash: HashKind,
        image: Vec<u8>,
        directories: &BTreeMap<Vec<u8>, crate::store::Oid>,
    ) -> Result<Vec<u8>, Error> {
        use super::Decoded;
        let view = match IndexView::decode_unchecked(image, hash, std::time::UNIX_EPOCH)? {
            Decoded::View(view) => view,
            Decoded::Sparse(image) => return Ok(image),
        };
        if !view.fully_staged() {
            return Ok(view.into_image());
        }
        let mut cache = Self::default();
        for (dir, &oid) in directories {
            let mut i = 0;
            for name in dir.split(|&b| b == b'/').filter(|p| !p.is_empty()) {
                i = cache.child(i, name);
            }
            let (start, end) = view.directory_range(dir);
            cache.dirs[i].cached = Some((end - start, oid.into()));
        }
        cache.bind(view.iter());
        cache.replace(&view)
    }

    /// Slower owned-index writers already have complete pre/post images.
    /// A merge of their sorted rows handles renames, stage changes, and D/F
    /// replacements without depending on each caller's notion of "changed".
    pub(crate) fn carry(hash: HashKind, old: &[u8], image: Vec<u8>) -> Result<Vec<u8>, Error> {
        use super::Decoded;
        if !old.windows(4).any(|tag| tag == b"TREE") {
            return Ok(image);
        }
        let Ok(Decoded::View(before)) =
            IndexView::decode_unchecked(old.to_vec(), hash, std::time::UNIX_EPOCH)
        else {
            return Ok(image);
        };
        Self::carry_from_view(hash, &before, image)
    }

    pub(crate) fn carry_from_view(
        hash: HashKind,
        before: &IndexView,
        image: Vec<u8>,
    ) -> Result<Vec<u8>, Error> {
        use super::Decoded;
        let Some(mut cache) = Self::read(before, hash) else {
            return Ok(image);
        };
        let after = match IndexView::decode_unchecked(image, hash, std::time::UNIX_EPOCH)? {
            Decoded::View(view) => view,
            Decoded::Sparse(image) => return Ok(image),
        };
        if after.extension(b"TREE").is_some() {
            return Ok(after.into_image());
        }
        cache.invalidate_changes(before.iter(), &after);
        cache.bind(after.iter());
        cache.replace(&after)
    }

    fn invalidate_changes<'a>(
        &mut self,
        before: impl Iterator<Item = EntryRef<'a>>,
        after: &IndexView,
    ) {
        let mut previous = before.peekable();
        for row in after.iter() {
            while let Some(removed) = previous.next_if(|old| old.path < row.path) {
                self.invalidate(removed.path);
            }
            if previous
                .next_if(|old| old.path == row.path)
                .is_none_or(|old| {
                    old.stage != 0
                        || row.stage != 0
                        || old.intent_to_add
                        || row.intent_to_add
                        || old.mode != row.mode
                        || old.id != row.id
                })
            {
                self.invalidate(row.path);
            }
        }
        for removed in previous {
            self.invalidate(removed.path);
        }
    }

    /// Row offsets (including IEOT) stay valid. Rebuild a trailing EOIE
    /// because replacing TREE can change the order and sizes of headers.
    pub(crate) fn replace(&self, view: &IndexView) -> Result<Vec<u8>, Error> {
        self.replace_with(view, |_| Ok(None))
    }

    /// Fixed-width row edits leave IEOT offsets intact. Apply them before
    /// computing the single checksum covering both the rows and extensions.
    /// `edit` returns the earliest byte offset modified in the row region,
    /// or `None` when the row bytes are untouched.
    pub(crate) fn replace_with(
        &self,
        view: &IndexView,
        edit: impl FnOnce(&mut [u8]) -> Result<Option<usize>, Error>,
    ) -> Result<Vec<u8>, Error> {
        use crate::inspection::{append_eoie, hash_bytes};
        let mut headers = view.extension(b"EOIE").map(|_| Vec::new());
        let mut out = Vec::with_capacity(view.data.len().saturating_add(1024));
        out.extend_from_slice(&view.data[..view.extensions.0]);
        let first_dirty = edit(&mut out)?.unwrap_or(view.extensions.0);
        for (tag, data) in crate::index_ext::extensions(view.extension_bytes())? {
            if !matches!(&tag, b"TREE" | b"EOIE") {
                let start = out.len();
                out.extend_from_slice(&tag);
                out.extend_from_slice(&(data.len() as u32).to_be_bytes());
                if let Some(headers) = &mut headers {
                    headers.extend_from_slice(&out[start..]);
                }
                out.extend_from_slice(data);
            }
        }
        let tree = self.extension()?;
        out.extend_from_slice(&tree);
        if let Some(mut headers) = headers {
            headers.extend_from_slice(&tree[..8]);
            let end = u32::try_from(view.extensions.0).map_err(|_| super::KernelError::Overflow)?;
            append_eoie(&mut out, end, hash_bytes(view.hash, &headers)?);
        }
        out.extend_from_slice(view.updated_checksum_from(&out, first_dirty)?.as_bytes());
        Ok(out)
    }

    pub(crate) fn extension(&self) -> Result<Vec<u8>, Error> {
        let mut out = b"TREE\0\0\0\0".to_vec();
        let mut pending = vec![(&[][..], 0)];
        while let Some((name, i)) = pending.pop() {
            let node = &self.dirs[i];
            let start = pending.len();
            pending.extend(
                node.children
                    .iter()
                    .map(|(name, &child)| (name.as_slice(), child)),
            );
            // Git compares sibling names by length, then by native bytes.
            pending[start..]
                .sort_unstable_by_key(|&(name, _)| std::cmp::Reverse((name.len(), name)));
            let children = pending.len() - start;
            out.extend_from_slice(name);
            out.push(0);
            if let Some((count, id)) = node.cached {
                writeln!(out, "{count} {children}")?;
                out.extend_from_slice(id.as_bytes());
            } else {
                writeln!(out, "-1 {children}")?;
            }
        }
        let len = u32::try_from(out.len() - 8)
            .map_err(|_| Error::UnsupportedCapability("cache-tree size"))?;
        out[4..8].copy_from_slice(&len.to_be_bytes());
        Ok(out)
    }
}
