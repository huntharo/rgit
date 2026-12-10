//! HEAD-to-index comparison pruned by the cache-tree (`TREE`) extension.
//!
//! A valid cache-tree node records the tree object that the index entries
//! below a directory would produce. When that object is also HEAD's tree at
//! the same directory, every entry below it is unchanged, so the HEAD tree is
//! read only where the two differ.

use std::collections::HashMap;

use rgit_kernel::oid::HashKind;
use rgit_kernel::tree;

use crate::inspection::{InspectionObjects, decode_tree, tree_mode_bits, validate_path};
use crate::{Error, IndexEntry, ObjectId, ObjectKind};

/// Valid nodes keyed by directory path ("" is the root), without a trailing
/// slash. Paths are only compared with validated HEAD directories, so a
/// node with an invalid path never matches.
pub(crate) struct CacheTree {
    nodes: HashMap<Vec<u8>, (usize, ObjectId)>,
}

impl CacheTree {
    /// Parse the extension; malformed data yields `None` (no shortcut).
    pub(crate) fn parse(mut data: &[u8], hash: HashKind) -> Option<Self> {
        let mut nodes = HashMap::new();
        // (path, children still to read) for each open ancestor.
        let mut open: Vec<(Vec<u8>, usize)> = Vec::new();
        let mut first = true;
        while first || !open.is_empty() {
            let nul = data.iter().position(|&byte| byte == 0)?;
            let name = &data[..nul];
            data = &data[nul + 1..];
            let space = data.iter().position(|&byte| byte == b' ')?;
            let count = parse_count(&data[..space])?;
            data = &data[space + 1..];
            let newline = data.iter().position(|&byte| byte == b'\n')?;
            let children = usize::try_from(parse_count(&data[..newline])?).ok()?;
            data = &data[newline + 1..];
            let path = match open.last_mut() {
                None if first && name.is_empty() => Vec::new(),
                Some((parent, remaining)) if !name.is_empty() && !name.contains(&b'/') => {
                    *remaining -= 1;
                    crate::status::join(parent, name)
                }
                _ => return None,
            };
            first = false;
            if count >= 0 {
                let (id, rest) = data.split_at_checked(hash.byte_len())?;
                data = rest;
                let id = ObjectId::from(rgit_kernel::oid::Oid::from_bytes(hash, id).ok()?);
                let count = usize::try_from(count).ok()?;
                if nodes.insert(path.clone(), (count, id)).is_some() {
                    return None;
                }
            }
            // Bound nesting by the remaining input: every child needs bytes.
            if children > data.len() {
                return None;
            }
            open.push((path, children));
            while open.last().is_some_and(|(_, remaining)| *remaining == 0) {
                open.pop();
            }
        }
        data.is_empty().then_some(Self { nodes })
    }

    /// Compute the tree ID of every directory whose index rows are all plain
    /// stage-zero entries, as `write-tree` would, without storing objects.
    /// Directories holding conflicts or intent-to-add rows get no node.
    pub(crate) fn from_index(index: &[IndexEntry], hash: HashKind) -> Result<Self, Error> {
        struct Level<'a> {
            path: &'a [u8],
            start: usize,
            data: Vec<u8>,
            valid: bool,
        }
        fn close(
            stack: &mut Vec<Level<'_>>,
            end: usize,
            hash: HashKind,
            nodes: &mut HashMap<Vec<u8>, (usize, ObjectId)>,
        ) -> Result<(), Error> {
            let Some(level) = stack.pop() else {
                return Ok(());
            };
            let id = level
                .valid
                .then(|| crate::write::hash_object(hash, ObjectKind::Tree, &level.data))
                .transpose()?;
            if let Some(id) = id {
                nodes.insert(level.path.to_vec(), (end - level.start, id));
            }
            if let Some(parent) = stack.last_mut() {
                match id {
                    Some(id) if parent.valid => {
                        let name = match level.path.iter().rposition(|&byte| byte == b'/') {
                            Some(slash) => &level.path[slash + 1..],
                            None => level.path,
                        };
                        parent.data.extend_from_slice(b"40000 ");
                        parent.data.extend_from_slice(name);
                        parent.data.push(0);
                        parent.data.extend_from_slice(id.as_bytes());
                    }
                    _ => parent.valid = false,
                }
            }
            Ok(())
        }

        let mut nodes = HashMap::new();
        let mut stack = vec![Level {
            path: b"",
            start: 0,
            data: Vec::new(),
            valid: true,
        }];
        for (position, entry) in index.iter().enumerate() {
            let path = entry.path.as_slice();
            let (directory, name) = match path.iter().rposition(|&byte| byte == b'/') {
                Some(slash) => (&path[..slash], &path[slash + 1..]),
                None => (&path[..0], path),
            };
            while let Some(open) = stack.last().map(|level| level.path)
                && !open.is_empty()
                && directory != open
                && !(directory.starts_with(open) && directory.get(open.len()) == Some(&b'/'))
            {
                close(&mut stack, position, hash, &mut nodes)?;
            }
            let open = stack.last().map_or(0, |level| level.path.len());
            if directory.len() > open {
                let start = if open == 0 { 0 } else { open + 1 };
                let mut end = start;
                for component in directory[start..].split(|&byte| byte == b'/') {
                    end += component.len();
                    stack.push(Level {
                        path: &directory[..end],
                        start: position,
                        data: Vec::new(),
                        valid: true,
                    });
                    end += 1;
                }
            }
            let Some(level) = stack.last_mut() else {
                break;
            };
            let mode: &[u8] = match entry.mode {
                0o100644 => b"100644",
                0o100755 => b"100755",
                0o120000 => b"120000",
                0o160000 => b"160000",
                _ => b"",
            };
            if entry.stage != 0 || entry.intent_to_add || mode.is_empty() {
                level.valid = false;
            } else if level.valid {
                level.data.extend_from_slice(mode);
                level.data.push(b' ');
                level.data.extend_from_slice(name);
                level.data.push(0);
                level.data.extend_from_slice(entry.id.as_bytes());
            }
        }
        while !stack.is_empty() {
            close(&mut stack, index.len(), hash, &mut nodes)?;
        }
        Ok(Self { nodes })
    }
}

fn parse_count(digits: &[u8]) -> Option<i64> {
    let text = std::str::from_utf8(digits).ok()?;
    if text.is_empty() || text.len() > 12 || text.starts_with('+') {
        return None;
    }
    let value: i64 = text.parse().ok()?;
    (value >= -1).then_some(value)
}

/// HEAD's entries, materialized only outside subtrees shared with the index.
pub(crate) struct HeadView {
    /// Sorted HEAD entries outside `shared`.
    pub(crate) entries: Vec<IndexEntry>,
    /// Sorted, disjoint index ranges whose entries equal HEAD's.
    shared: Vec<(usize, usize)>,
}

impl HeadView {
    pub(crate) fn empty() -> Self {
        Self {
            entries: Vec::new(),
            shared: Vec::new(),
        }
    }

    /// Index rows outside the ranges identical to HEAD, in order.
    pub(crate) fn outside_shared<'a>(&self, index: &'a [IndexEntry]) -> Vec<&'a IndexEntry> {
        let mut rows = Vec::new();
        let mut cursor = 0;
        for &(start, end) in &self.shared {
            rows.extend(&index[cursor..start]);
            cursor = end;
        }
        rows.extend(&index[cursor..]);
        rows
    }

    /// Whether index row `position` lies in a range identical to HEAD.
    pub(crate) fn is_shared(&self, position: usize) -> bool {
        let at = self.shared.partition_point(|&(_, end)| end <= position);
        self.shared
            .get(at)
            .is_some_and(|&(start, _)| start <= position)
    }

    /// HEAD's version of `path`: materialized, or the identical index row.
    pub(crate) fn get<'a>(
        &'a self,
        path: &[u8],
        index: &'a [IndexEntry],
    ) -> Option<&'a IndexEntry> {
        if let Ok(found) = self
            .entries
            .binary_search_by(|entry| entry.path.as_slice().cmp(path))
        {
            return Some(&self.entries[found]);
        }
        let position = index.partition_point(|entry| entry.path.as_slice() < path);
        (index.get(position)?.path == path && self.is_shared(position)).then(|| &index[position])
    }
}

/// Read HEAD's tree, skipping every directory whose cache-tree node names the
/// same tree and covers exactly the plain stage-zero index rows below it.
pub(crate) fn head_view(
    objects: &mut InspectionObjects,
    head: ObjectId,
    hash: HashKind,
    index: &[IndexEntry],
    cache: Option<&CacheTree>,
) -> Result<HeadView, Error> {
    let root = objects.tree_id(head, hash)?;
    let mut view = HeadView::empty();
    let mut pending = vec![(Vec::new(), root)];
    while let Some((directory, id)) = pending.pop() {
        if let Some(range) = cache.and_then(|cache| shared_range(cache, &directory, id, index))
            && !objects.is_replaced(id)?
        {
            view.shared.push(range);
            continue;
        }
        let (actual, data) = objects.read(id)?;
        if actual != ObjectKind::Tree {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Tree,
                actual,
            });
        }
        for row in decode_tree(&data, hash)? {
            let path = crate::status::join(&directory, row.name);
            validate_path(&path)?;
            if row.mode == tree::TreeMode::Tree {
                pending.push((path, row.oid.into()));
            } else {
                view.entries.push(IndexEntry {
                    path,
                    id: row.oid.into(),
                    mode: tree_mode_bits(row.mode),
                    stage: 0,
                    assume_unchanged: false,
                    skip_worktree: false,
                    intent_to_add: false,
                });
            }
        }
    }
    view.entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    view.shared.sort_unstable();
    Ok(view)
}

fn shared_range(
    cache: &CacheTree,
    directory: &[u8],
    id: ObjectId,
    index: &[IndexEntry],
) -> Option<(usize, usize)> {
    let &(count, cached) = cache.nodes.get(directory)?;
    if cached != id {
        return None;
    }
    let (start, end) = if directory.is_empty() {
        (0, index.len())
    } else {
        let prefix = [directory, b"/"].concat();
        let start = index.partition_point(|entry| entry.path < prefix);
        let len = index[start..].partition_point(|entry| entry.path.starts_with(&prefix));
        (start, start + len)
    };
    let rows = &index[start..end];
    (rows.len() == count
        && rows.iter().all(|entry| {
            entry.stage == 0 && !entry.intent_to_add && entry.mode & 0o170000 != 0o040000
        }))
    .then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(byte: u8) -> Vec<u8> {
        vec![byte; 20]
    }

    #[test]
    fn parses_preorder_nodes_and_rejects_malformed_framing()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut data = b"\x003 2\n".to_vec();
        data.extend(oid(1));
        data.extend(b"a\x00-1 1\n");
        data.extend(b"b\x001 0\n");
        data.extend(oid(2));
        data.extend(b"c\x001 0\n");
        data.extend(oid(3));
        let tree = CacheTree::parse(&data, HashKind::Sha1).ok_or("valid cache tree")?;
        let mut keys: Vec<_> = tree.nodes.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, [b"".to_vec(), b"a/b".to_vec(), b"c".to_vec()]);
        assert_eq!(tree.nodes[b"a/b".as_slice()].0, 1);
        for end in 0..data.len() {
            assert!(
                CacheTree::parse(&data[..end], HashKind::Sha1).is_none(),
                "{end}"
            );
        }
        let mut trailing = data.clone();
        trailing.push(0);
        assert!(CacheTree::parse(&trailing, HashKind::Sha1).is_none());
        for bad in [
            &b"x\x001 0\n"[..],
            b"\x00+1 0\n",
            b"\x00-2 0\n",
            b"\x001 1\n",
        ] {
            let mut data = bad.to_vec();
            data.extend(oid(4));
            assert!(CacheTree::parse(&data, HashKind::Sha1).is_none());
        }
        let mut slash = b"\x00-1 1\n".to_vec();
        slash.extend(b"a/b\x001 0\n");
        slash.extend(oid(5));
        assert!(CacheTree::parse(&slash, HashKind::Sha1).is_none());
        Ok(())
    }

    #[test]
    fn shared_ranges_answer_membership_and_lookup() {
        let entry = |path: &[u8]| IndexEntry {
            path: path.to_vec(),
            mode: 0o100644,
            id: ObjectId::null(HashKind::Sha1),
            stage: 0,
            assume_unchanged: false,
            skip_worktree: false,
            intent_to_add: false,
        };
        let index = [entry(b"a/x"), entry(b"a/y"), entry(b"b"), entry(b"c/z")];
        let view = HeadView {
            entries: vec![entry(b"b")],
            shared: vec![(0, 2), (3, 4)],
        };
        let shared: Vec<_> = (0..4).map(|i| view.is_shared(i)).collect();
        assert_eq!(shared, [true, true, false, true]);
        assert!(view.get(b"a/y", &index).is_some());
        assert!(view.get(b"b", &index).is_some());
        assert!(view.get(b"c/z", &index).is_some());
        assert!(view.get(b"a", &index).is_none());
        assert!(view.get(b"d", &index).is_none());
    }
}
