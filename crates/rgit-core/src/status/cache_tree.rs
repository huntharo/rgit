//! HEAD-to-index comparison pruned by the cache-tree (`TREE`) extension.
//!
//! A valid cache-tree node records the tree object that the index entries
//! below a directory would produce. When that object is also HEAD's tree at
//! the same directory, every entry below it is unchanged, so the HEAD tree is
//! read only where the two differ.

use rgit_kernel::oid::HashKind;
use rgit_kernel::tree;

use crate::inspection::{InspectionObjects, decode_tree, tree_mode_bits, validate_path};
use crate::store::index::IndexView;
use crate::{Error, IndexEntry, ObjectId, ObjectKind};

/// One directory of the cache-tree, in preorder.
pub(crate) struct Node<'a> {
    /// The last path component ("" for the root), borrowed from the
    /// extension or the index.
    name: &'a [u8],
    /// Entry count and tree ID of a valid node.
    pub(crate) valid: Option<(usize, ObjectId)>,
    /// One past this node's last descendant.
    end: usize,
}

/// Cache-tree nodes in preorder; the root is first. Names borrow from the
/// index, so no directory path is allocated. Sibling names are unique.
pub(crate) struct CacheTree<'a> {
    pub(crate) nodes: Vec<Node<'a>>,
}

impl<'a> CacheTree<'a> {
    pub(crate) fn for_index(index: &'a IndexView, hash: HashKind) -> Result<Self, Error> {
        match index
            .extension(b"TREE")
            .and_then(|data| Self::parse(data, hash))
        {
            Some(tree) => Ok(tree),
            None => Self::from_index(index, hash),
        }
    }

    /// Parse the extension; malformed data yields `None` (no shortcut).
    pub(crate) fn parse(mut data: &'a [u8], hash: HashKind) -> Option<Self> {
        let mut nodes: Vec<Node<'a>> = Vec::new();
        // (node, children still to read) for each open ancestor.
        let mut open: Vec<(usize, usize)> = Vec::new();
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
            match open.last_mut() {
                None if first && name.is_empty() => {}
                Some((_, remaining)) if !name.is_empty() && !name.contains(&b'/') => {
                    *remaining -= 1;
                }
                _ => return None,
            }
            first = false;
            let valid = if count >= 0 {
                let (id, rest) = data.split_at_checked(hash.byte_len())?;
                data = rest;
                let id = ObjectId::from(rgit_kernel::oid::Oid::from_bytes(hash, id).ok()?);
                Some((usize::try_from(count).ok()?, id))
            } else {
                None
            };
            // Bound nesting by the remaining input: every child needs bytes.
            if children > data.len() {
                return None;
            }
            open.push((nodes.len(), children));
            nodes.push(Node {
                name,
                valid,
                end: 0,
            });
            while let Some(&(node, 0)) = open.last() {
                nodes[node].end = nodes.len();
                open.pop();
            }
        }
        let tree = Self { nodes };
        (data.is_empty() && tree.unique_siblings()).then_some(tree)
    }

    /// A repeated sibling name makes a path ambiguous.
    fn unique_siblings(&self) -> bool {
        let mut names = Vec::new();
        for node in 0..self.nodes.len() {
            let mut iter = self.children(node).map(|(name, _)| name);
            let Some(first) = iter.next() else {
                continue;
            };
            let Some(second) = iter.next() else {
                continue;
            };
            if let Some(third) = iter.next() {
                names.clear();
                names.push(first);
                names.push(second);
                names.push(third);
                names.extend(iter);
                names.sort_unstable();
                if names.windows(2).any(|pair| pair[0] == pair[1]) {
                    return false;
                }
            } else if first == second {
                return false;
            }
        }
        true
    }

    pub(crate) fn children(&self, node: usize) -> impl Iterator<Item = (&'a [u8], usize)> + '_ {
        let end = self.nodes.get(node).map_or(0, |node| node.end);
        let mut next = node + 1;
        std::iter::from_fn(move || {
            let child = self.nodes.get(next).filter(|_| next < end)?;
            let found = (child.name, next);
            next = child.end.max(next + 1);
            Some(found)
        })
    }

    /// Children of `node` sorted by name, for repeated lookups.
    fn child_index(&self, node: usize) -> Vec<(&'a [u8], usize)> {
        let mut children: Vec<_> = self.children(node).collect();
        children.sort_unstable();
        children
    }

    /// Compute the tree ID of every directory whose index rows are all plain
    /// stage-zero entries, as `write-tree` would, without storing objects.
    /// Directories holding conflicts or intent-to-add rows get no tree ID.
    pub(crate) fn from_index(index: &'a IndexView, hash: HashKind) -> Result<Self, Error> {
        Self::from_rows(index.iter(), hash)
    }

    /// Keep only previously cached IDs independently reproduced from the
    /// next staged rows. Invalid ancestors can still carry valid children.
    pub(crate) fn retained(
        entries: impl Iterator<Item = crate::store::index::EntryRef<'a>>,
        previous: &[ObjectId],
        hash: HashKind,
    ) -> Result<Vec<u8>, Error> {
        use std::io::Write;
        let known: std::collections::HashSet<_> = previous.iter().copied().collect();
        let tree = Self::from_rows(entries, hash)?;
        let mut pending = vec![0];
        let mut out = Vec::new();
        while let Some(i) = pending.pop() {
            let node = &tree.nodes[i];
            let start = pending.len();
            pending.extend(tree.children(i).map(|(_, child)| child));
            // Git orders cache-tree siblings by length, then native bytes.
            pending[start..].sort_unstable_by_key(|&child| {
                let name = tree.nodes[child].name;
                std::cmp::Reverse((name.len(), name))
            });
            let children = pending.len() - start;
            out.extend_from_slice(node.name);
            out.push(0);
            if let Some((count, id)) = node.valid.filter(|(_, id)| known.contains(id)) {
                writeln!(out, "{count} {children}")?;
                out.extend_from_slice(id.as_bytes());
            } else {
                writeln!(out, "-1 {children}")?;
            }
        }
        Ok(out)
    }

    pub(super) fn from_rows(
        entries: impl Iterator<Item = crate::store::index::EntryRef<'a>>,
        hash: HashKind,
    ) -> Result<Self, Error> {
        Self::visit_rows(entries, hash, |_, _, _| Ok(()))
    }

    /// Stream the independently derived identities and their stage-zero
    /// ranges in postorder. Never infer a range from an untrusted TREE count.
    pub(crate) fn visit_rows(
        entries: impl Iterator<Item = crate::store::index::EntryRef<'a>>,
        hash: HashKind,
        mut visit: impl FnMut(std::ops::Range<usize>, ObjectId, Vec<u8>) -> Result<(), Error>,
    ) -> Result<Self, Error> {
        struct Level<'a> {
            path: &'a [u8],
            node: usize,
            start: usize,
            data: Vec<u8>,
            valid: bool,
        }
        fn close<'a>(
            stack: &mut Vec<Level<'a>>,
            end: usize,
            hash: HashKind,
            nodes: &mut [Node<'a>],
            next: usize,
            visit: &mut impl FnMut(std::ops::Range<usize>, ObjectId, Vec<u8>) -> Result<(), Error>,
        ) -> Result<(), Error> {
            let Some(level) = stack.pop() else {
                return Ok(());
            };
            let id = level
                .valid
                .then(|| crate::write::hash_object(hash, ObjectKind::Tree, &level.data))
                .transpose()?;
            if let Some(id) = id {
                visit(level.start..end, id, level.data)?;
            }
            if let Some(node) = nodes.get_mut(level.node) {
                node.valid = id.map(|id| (end - level.start, id));
                node.end = next;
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

        let mut nodes = vec![Node {
            name: b"",
            valid: None,
            end: 0,
        }];
        let mut stack = vec![Level {
            path: b"",
            node: 0,
            start: 0,
            data: Vec::new(),
            valid: true,
        }];
        let mut count = 0;
        for (position, entry) in entries.enumerate() {
            count += 1;
            // Sparse directories are already trees. Their trailing slash
            // belongs to the index sort key, not the tree record.
            let path = if entry.mode == 0o040000 {
                entry.path.strip_suffix(b"/").unwrap_or(entry.path)
            } else {
                entry.path
            };
            let (directory, name) = match path.iter().rposition(|&byte| byte == b'/') {
                Some(slash) => (&path[..slash], &path[slash + 1..]),
                None => (&path[..0], path),
            };
            while let Some(open) = stack.last().map(|level| level.path)
                && !open.is_empty()
                && directory != open
                && !(directory.starts_with(open) && directory.get(open.len()) == Some(&b'/'))
            {
                let next = nodes.len();
                close(&mut stack, position, hash, &mut nodes, next, &mut visit)?;
            }
            let open = stack.last().map_or(0, |level| level.path.len());
            if directory.len() > open {
                let start = if open == 0 { 0 } else { open + 1 };
                let mut end = start;
                for component in directory[start..].split(|&byte| byte == b'/') {
                    end += component.len();
                    stack.push(Level {
                        path: &directory[..end],
                        node: nodes.len(),
                        start: position,
                        data: Vec::new(),
                        valid: true,
                    });
                    nodes.push(Node {
                        name: component,
                        valid: None,
                        end: 0,
                    });
                    end += 1;
                }
            }
            let Some(level) = stack.last_mut() else {
                break;
            };
            let mode: &[u8] = match entry.mode {
                0o040000 if entry.skip_worktree && entry.path.ends_with(b"/") => b"40000",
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
            let next = nodes.len();
            close(&mut stack, count, hash, &mut nodes, next, &mut visit)?;
        }
        Ok(Self { nodes })
    }
}

fn parse_count(digits: &[u8]) -> Option<i64> {
    if digits.is_empty() || digits.len() > 12 {
        return None;
    }
    if digits == b"-1" {
        return Some(-1);
    }
    let mut value: i64 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(i64::from(b - b'0'))?;
    }
    Some(value)
}

/// HEAD's entries, materialized only outside subtrees shared with the index.
pub(crate) struct HeadView {
    /// Sorted HEAD entries outside `shared`.
    pub(crate) entries: Vec<IndexEntry>,
    /// Sorted, disjoint index ranges whose entries equal HEAD's.
    shared: Vec<(usize, usize)>,
}

impl HeadView {
    pub(super) fn shared_index(len: usize) -> Self {
        Self {
            entries: Vec::new(),
            shared: vec![(0, len)],
        }
    }

    pub(crate) fn empty() -> Self {
        Self {
            entries: Vec::new(),
            shared: Vec::new(),
        }
    }

    /// Positions of index rows outside the ranges identical to HEAD, in order.
    pub(crate) fn outside_shared(&self, len: usize) -> impl Iterator<Item = usize> + use<> {
        let mut gaps = Vec::with_capacity(self.shared.len() + 1);
        let mut cursor = 0;
        for &(start, end) in &self.shared {
            gaps.push(cursor..start.max(cursor));
            cursor = end.max(cursor);
        }
        gaps.push(cursor..len.max(cursor));
        gaps.into_iter().flatten()
    }

    /// Whether index row `position` lies in a range identical to HEAD.
    pub(crate) fn is_shared(&self, position: usize) -> bool {
        let at = self.shared.partition_point(|&(_, end)| end <= position);
        self.shared
            .get(at)
            .is_some_and(|&(start, _)| start <= position)
    }

    /// HEAD's version of `path`: materialized, or the identical index row.
    pub(crate) fn get(&self, path: &[u8], index: &IndexView) -> Option<IndexEntry> {
        if let Ok(found) = self
            .entries
            .binary_search_by(|entry| entry.path.as_slice().cmp(path))
        {
            return self.entries.get(found).cloned();
        }
        let position = index.lower_bound(path);
        let entry = index.get(position)?;
        (entry.path == path && self.is_shared(position)).then(|| entry.to_index_entry())
    }
}

/// Read HEAD's tree `root`, skipping every directory whose cache-tree node
/// names the same tree and covers exactly the plain stage-zero index rows
/// below it. Unchanged leaf entries in visited directories are also folded
/// directly into `shared` ranges without allocating `IndexEntry` structs.
pub(crate) fn head_view(
    objects: &mut InspectionObjects,
    root: ObjectId,
    hash: HashKind,
    index: &IndexView,
    cache: Option<&CacheTree<'_>>,
    policy: crate::bomb_guard::BombGuardPolicy,
) -> Result<HeadView, Error> {
    let mut view = HeadView::empty();
    let root_node = cache.filter(|cache| !cache.nodes.is_empty()).map(|_| 0);
    if let (Some(cache), Some(node)) = (cache, root_node)
        && let Some(range) = shared_range(cache, node, b"", root, index)
        && !objects.is_replaced(root)?
    {
        view.shared.push(range);
        return Ok(view);
    }
    let mut pending = vec![(Vec::new(), root, root_node, 0)];
    let mut guard = crate::bomb_guard::DagTracker::new(policy, "status");
    let mut visited = 0u32;
    let mut trees_read = 0usize;
    let fully_staged = index.fully_staged();
    let push_shared = |shared: &mut Vec<(usize, usize)>, range: (usize, usize)| {
        if range.0 < range.1 {
            if let Some(last) = shared.last_mut()
                && last.1 == range.0
            {
                last.1 = range.1;
            } else {
                shared.push(range);
            }
        }
    };
    while let Some((directory, id, node, depth)) = pending.pop() {
        if depth >= 128 {
            return Err(Error::UnsupportedCapability("tree plumbing depth limit"));
        }
        trees_read += 1;
        if trees_read == 8 {
            objects.expect_long_walk();
        }
        let (actual, data) = objects.read(id)?;
        if actual != ObjectKind::Tree {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Tree,
                actual,
            });
        }
        let children = match (cache, node) {
            (Some(cache), Some(node)) => cache.child_index(node),
            _ => Vec::new(),
        };
        let (dir_start, dir_end) = index.directory_range(&directory);
        let prefix_len = if directory.is_empty() {
            0
        } else {
            directory.len() + 1
        };
        let mut idx_pos = dir_start;
        let rows = decode_tree(&data, hash)?;
        for row in rows {
            visited = visited
                .checked_add(1)
                .ok_or(Error::UnsupportedCapability("tree plumbing entry limit"))?;
            guard.charge_entries(1)?;
            if row.mode == tree::TreeMode::Tree {
                let path = crate::status::join(&directory, row.name);
                validate_path(&path)?;
                let child = children
                    .binary_search_by(|(name, _)| name.cmp(&row.name))
                    .ok()
                    .and_then(|found| children.get(found))
                    .map(|&(_, child)| child);
                let child_id: ObjectId = row.oid.into();
                if let (Some(c), Some(n)) = (cache, child)
                    && let Some(range) = shared_range(c, n, &path, child_id, index)
                    && !objects.is_replaced(child_id)?
                {
                    push_shared(&mut view.shared, range);
                    continue;
                }
                let allow_root_preflight = cache.is_none() || index.len() == 0;
                guard.on_tree_edge(root, child_id, hash, allow_root_preflight, &mut |oid| {
                    let (kind, bytes) = objects.read(oid)?;
                    if kind != ObjectKind::Tree {
                        return Err(Error::UnexpectedKind {
                            expected: ObjectKind::Tree,
                            actual: kind,
                        });
                    }
                    Ok(bytes)
                })?;
                crate::bomb_guard::try_reserve_entries(&mut pending, 1, "status")?;
                pending.push((path, child_id, child, depth + 1));
            } else {
                // Both decoded tree entries and index rows under `directory` are
                // sorted in identical native byte order. Match unchanged leaves
                // directly against the index without allocating `IndexEntry`.
                while idx_pos < dir_end && &index.path(idx_pos)[prefix_len..] < row.name {
                    idx_pos += 1;
                }
                if idx_pos < dir_end && &index.path(idx_pos)[prefix_len..] == row.name {
                    let expected_mode = tree_mode_bits(row.mode);
                    let expected_id: ObjectId = row.oid.into();
                    if let Some(entry) = index.get(idx_pos)
                        && entry.stage == 0
                        && !entry.intent_to_add
                        && entry.mode == expected_mode
                        && entry.id == expected_id
                        && (fully_staged
                            || idx_pos + 1 >= dir_end
                            || index.path(idx_pos + 1) != entry.path)
                    {
                        validate_path(row.name)?;
                        push_shared(&mut view.shared, (idx_pos, idx_pos + 1));
                        idx_pos += 1;
                        continue;
                    }
                }
                let path = crate::status::join(&directory, row.name);
                validate_path(&path)?;
                crate::bomb_guard::try_reserve_entries(&mut view.entries, 1, "status")?;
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
    if view.shared.len() > 1 {
        let mut write = 0usize;
        for read in 1..view.shared.len() {
            let next = view.shared[read];
            if view.shared[write].1 == next.0 {
                view.shared[write].1 = next.1;
            } else {
                write += 1;
                view.shared[write] = next;
            }
        }
        view.shared.truncate(write + 1);
    }
    Ok(view)
}

fn shared_range(
    cache: &CacheTree<'_>,
    node: usize,
    directory: &[u8],
    id: ObjectId,
    index: &IndexView,
) -> Option<(usize, usize)> {
    let (count, cached) = cache.nodes.get(node)?.valid?;
    if cached != id {
        return None;
    }
    let (start, end) = index.directory_range(directory);
    (end - start == count
        && (index.fully_staged()
            || (start..end).all(|position| {
                index.stage(position) == 0
                    && index.mode(position) & 0o170000 != 0o040000
                    && !index.intent_to_add(position)
            })))
    .then_some((start, end))
}

#[derive(Clone, Copy)]
struct V2Row {
    record: u32,
    path: u32,
    path_len: u32,
}

/// Borrowed, validated view over a plain stage-zero v2 index slab. Allows
/// cached tree-to-index diffs to run full cryptographic checksum verification
/// on one background thread from byte 0 while parsing, walking `TREE`, and
/// diffing blobs concurrently on the calling thread without extra threads or
/// buffer copies.
pub(crate) struct BorrowedV2Index<'a> {
    data: &'a [u8],
    hash: HashKind,
    rows: Vec<V2Row>,
    extensions: (usize, usize),
}

impl<'a> BorrowedV2Index<'a> {
    /// Parse and validate a plain stage-zero v2 index. Returns `None` for any
    /// non-v2, conflicted, sparse, split, REUC, or malformed image so callers
    /// fall back to the canonical `IndexView` reader.
    pub(crate) fn parse(data: &'a [u8], hash: HashKind) -> Option<Self> {
        const HEADER: usize = 12;
        const STAT_LEN: usize = 40;
        const NAME_LEN: u16 = 0x0fff;
        let width = hash.byte_len();
        let end = data.len().checked_sub(width)?;
        if end < HEADER || u32::try_from(data.len()).is_err() {
            return None;
        }
        let body = &data[..end];
        if &body[..8] != b"DIRC\0\0\0\x02" {
            return None;
        }
        let count = u32::from_be_bytes([body[8], body[9], body[10], body[11]]) as usize;
        if count > (body.len() - HEADER) / (STAT_LEN + width + 3) {
            return None;
        }
        let mut rows = Vec::with_capacity(count);
        let mut cursor = HEADER;
        let mut prefixes: Vec<&'a [u8]> = Vec::new();
        let mut previous: Option<&'a [u8]> = None;
        for _ in 0..count {
            let record = cursor;
            let fixed = record.checked_add(STAT_LEN + width + 2)?;
            if fixed > body.len() {
                return None;
            }
            let mode = u32::from_be_bytes([
                body[record + 24],
                body[record + 25],
                body[record + 26],
                body[record + 27],
            ]);
            if !matches!(mode, 0o100644 | 0o100755 | 0o120000 | 0o160000) {
                return None;
            }
            let flags = u16::from_be_bytes([body[fixed - 2], body[fixed - 1]]);
            // Reject extended flags (illegal in v2) and non-zero stages.
            if flags & 0x7000 != 0 {
                return None;
            }
            let short = flags & NAME_LEN;
            let rest = body.get(fixed..)?;
            let path_len = if short != NAME_LEN {
                usize::from(short)
            } else {
                rest.iter().position(|&b| b == 0)?
            };
            let path = rest.get(..path_len)?;
            if usize::from(short) != path_len.min(usize::from(NAME_LEN)) {
                return None;
            }
            let pad_start = fixed + path_len;
            let padding = 8 - ((pad_start - record) % 8);
            let pad = body.get(pad_start..pad_start + padding)?;
            if pad.iter().any(|&b| b != 0) {
                return None;
            }
            if !is_fast_plain_path(path) && validate_path(path).is_err() {
                return None;
            }
            if let Some(prev) = previous {
                if prev >= path {
                    return None;
                }
                if path.get(prev.len()).is_some_and(|&c| c <= b'/') && path.starts_with(prev) {
                    prefixes.push(prev);
                }
                while let Some(&prefix) = prefixes.last() {
                    match path.strip_prefix(prefix).and_then(|r| r.first()) {
                        Some(b'/') => return None,
                        Some(&c) if c < b'/' => break,
                        _ => {}
                    }
                    prefixes.pop();
                }
            }
            previous = Some(path);
            rows.push(V2Row {
                record: record as u32,
                path: fixed as u32,
                path_len: path_len as u32,
            });
            cursor = pad_start + padding;
        }
        let mut rest = &body[cursor..];
        while !rest.is_empty() {
            let (head, tail) = rest.split_at_checked(8)?;
            let size = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
            rest = tail.get(size..)?;
            match &head[..4] {
                b"link" | b"sdir" | b"REUC" => return None,
                sig if sig[0].is_ascii_uppercase() => {}
                _ => return None,
            }
        }
        Some(Self {
            data,
            hash,
            rows,
            extensions: (cursor, end),
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    #[inline]
    pub(crate) fn path(&self, pos: usize) -> &'a [u8] {
        let row = self.rows[pos];
        let start = row.path as usize;
        &self.data[start..start + row.path_len as usize]
    }

    #[inline]
    pub(crate) fn mode(&self, pos: usize) -> u32 {
        let at = self.rows[pos].record as usize + 24;
        u32::from_be_bytes([
            self.data[at],
            self.data[at + 1],
            self.data[at + 2],
            self.data[at + 3],
        ])
    }

    #[inline]
    pub(crate) fn id(&self, pos: usize) -> ObjectId {
        let at = self.rows[pos].record as usize + 40;
        match self.hash {
            HashKind::Sha1 => {
                let mut bytes = [0u8; 20];
                bytes.copy_from_slice(&self.data[at..at + 20]);
                ObjectId::Sha1(bytes)
            }
            HashKind::Sha256 => {
                let mut bytes = [0u8; 32];
                bytes.copy_from_slice(&self.data[at..at + 32]);
                ObjectId::Sha256(bytes)
            }
        }
    }

    pub(crate) fn entry(&self, pos: usize) -> Option<IndexEntry> {
        let row = *self.rows.get(pos)?;
        let record = row.record as usize;
        let width = self.hash.byte_len();
        let flags = u16::from_be_bytes([
            self.data[record + 40 + width],
            self.data[record + 40 + width + 1],
        ]);
        Some(IndexEntry {
            path: self.path(pos).to_vec(),
            mode: self.mode(pos),
            id: self.id(pos),
            stage: 0,
            assume_unchanged: flags & 0x8000 != 0,
            skip_worktree: false,
            intent_to_add: false,
        })
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn entry_ref(&self, pos: usize) -> Option<crate::store::index::EntryRef<'a>> {
        let row = *self.rows.get(pos)?;
        let r = row.record as usize;
        let width = self.hash.byte_len();
        let flags = u16::from_be_bytes([self.data[r + 40 + width], self.data[r + 40 + width + 1]]);
        let u32_at = |off: usize| {
            u32::from_be_bytes([
                self.data[r + off],
                self.data[r + off + 1],
                self.data[r + off + 2],
                self.data[r + off + 3],
            ])
        };
        let stat = crate::inspection::Stat {
            ctime: crate::inspection::Time {
                secs: u32_at(0),
                nsecs: u32_at(4),
            },
            mtime: crate::inspection::Time {
                secs: u32_at(8),
                nsecs: u32_at(12),
            },
            dev: u32_at(16),
            ino: u32_at(20),
            uid: u32_at(28),
            gid: u32_at(32),
            size: u32_at(36),
        };
        Some(crate::store::index::EntryRef {
            path: self.path(pos),
            mode: u32_at(24),
            id: self.id(pos),
            stat,
            stage: 0,
            assume_valid: flags & 0x8000 != 0,
            skip_worktree: false,
            intent_to_add: false,
        })
    }

    #[cfg(not(target_os = "macos"))]
    #[inline]
    pub(crate) fn assume_unchanged(&self, pos: usize) -> bool {
        let record = self.rows[pos].record as usize;
        let width = self.hash.byte_len();
        (self.data[record + 40 + width] & 0x80) != 0
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn has_fsmonitor(&self) -> bool {
        self.extension(b"FSMN").is_some()
    }

    #[cfg(not(target_os = "macos"))]
    fn partition_by_dir(&self, workers: usize) -> Vec<(usize, usize)> {
        let len = self.rows.len();
        let workers = workers.min(len / 64).max(1);
        if workers <= 1 {
            return vec![(0, len)];
        }
        fn parent_dir(path: &[u8]) -> &[u8] {
            match path.iter().rposition(|&b| b == b'/') {
                Some(end) => &path[..end],
                None => b"",
            }
        }
        let mut ranges = Vec::with_capacity(workers);
        let mut cursor = 0usize;
        for chunk_idx in 0..workers {
            let remaining_chunks = workers - chunk_idx;
            if remaining_chunks == 1 {
                if cursor < len {
                    ranges.push((cursor, len));
                }
                break;
            }
            let remaining_items = len - cursor;
            if remaining_items <= remaining_chunks {
                ranges.push((cursor, len));
                break;
            }
            let ideal = remaining_items.div_ceil(remaining_chunks);
            let target = cursor + ideal;
            let window = (ideal / 2).min(64);
            let low = target.saturating_sub(window).max(cursor + 1);
            let high = target
                .saturating_add(window)
                .min(len - (remaining_chunks - 1));
            let mut split = target.clamp(low, high);
            let is_boundary =
                |pos: usize| parent_dir(self.path(pos)) != parent_dir(self.path(pos - 1));
            let max_delta = target.saturating_sub(low).max(high.saturating_sub(target));
            for delta in 0..=max_delta {
                if let Some(left) = target.checked_sub(delta)
                    && left >= low
                    && left <= high
                    && is_boundary(left)
                {
                    split = left;
                    break;
                }
                if delta > 0
                    && let Some(right) = target.checked_add(delta)
                    && right >= low
                    && right <= high
                    && is_boundary(right)
                {
                    split = right;
                    break;
                }
            }
            if split > cursor {
                ranges.push((cursor, split));
                cursor = split;
            }
        }
        ranges
    }

    /// Parallel anchored stat pass directly over raw v2 index bytes, avoiding
    /// `IndexView` decoding, `ObjectId` copies, and full-index status arrays.
    /// Returns `(sorted_dirty_positions, saw_gitlink, parallel_batch)`.
    #[cfg(not(target_os = "macos"))]
    pub(crate) fn parallel_stat_dirty(
        &self,
        anchor: &crate::fsx::Anchor,
        policy: &crate::status::StatPolicy,
    ) -> (Vec<usize>, bool, bool) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let count = self.rows.len();
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get().min(12));
        let target_workers = if count >= 512 && !crate::diff::failpoint_active() {
            cpus.min(count.div_ceil(256).max(2))
        } else {
            1
        };
        if target_workers <= 1 {
            let mut dirs = crate::status::DirCache::new(anchor);
            let mut dirty = Vec::new();
            let mut saw_gitlink = false;
            for pos in 0..count {
                let record = self.rows[pos].record as usize;
                let raw = &self.data[record..record + 40];
                let mode = u32::from_be_bytes([raw[24], raw[25], raw[26], raw[27]]);
                if mode == crate::submodule::GITLINK {
                    saw_gitlink = true;
                    dirty.push(pos);
                } else if self.assume_unchanged(pos)
                    || !matches!(mode, 0o100644 | 0o100755 | 0o120000)
                    || !policy.candidate_raw(raw)
                    || !matches!(dirs.lstat(self.path(pos)), Ok(Some(meta)) if policy.unchanged_raw(raw, &meta))
                {
                    dirty.push(pos);
                }
            }
            return (dirty, saw_gitlink, false);
        }
        let ranges = self.partition_by_dir(target_workers * 4);
        let parallel_batch = ranges.len() > 1;
        let workers = target_workers.min(ranges.len());
        let next_idx = AtomicUsize::new(0);
        let saw_gitlink = AtomicBool::new(false);
        let io_scope = crate::fsx::current_io_scope();
        let run = || {
            let _guard = crate::fsx::enter_io_scope(io_scope.clone());
            let mut dirs = crate::status::DirCache::new(anchor);
            let mut local_dirty = Vec::new();
            let mut local_gitlink = false;
            loop {
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                let Some(&(lo, hi)) = ranges.get(idx) else {
                    break;
                };
                for pos in lo..hi {
                    let record = self.rows[pos].record as usize;
                    let raw = &self.data[record..record + 40];
                    let mode = u32::from_be_bytes([raw[24], raw[25], raw[26], raw[27]]);
                    if mode == crate::submodule::GITLINK {
                        local_gitlink = true;
                        local_dirty.push(pos);
                    } else if self.assume_unchanged(pos)
                        || !matches!(mode, 0o100644 | 0o100755 | 0o120000)
                        || !policy.candidate_raw(raw)
                        || !matches!(dirs.lstat(self.path(pos)), Ok(Some(meta)) if policy.unchanged_raw(raw, &meta))
                    {
                        local_dirty.push(pos);
                    }
                }
            }
            if local_gitlink {
                saw_gitlink.store(true, Ordering::Relaxed);
            }
            local_dirty
        };
        let mut per_worker: Vec<Vec<usize>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers.saturating_sub(1));
            for _ in 1..workers {
                let run = &run;
                handles.push(std::thread::Builder::new().spawn_scoped(scope, run).ok());
            }
            let mut out = Vec::with_capacity(workers);
            out.push(run());
            for handle in handles.into_iter().flatten() {
                out.push(handle.join().unwrap_or_default());
            }
            out
        });
        let total: usize = per_worker.iter().map(Vec::len).sum();
        let mut dirty = Vec::with_capacity(total);
        for chunk in per_worker.drain(..) {
            dirty.extend(chunk);
        }
        if dirty.len() > 1 {
            dirty.sort_unstable();
        }
        (dirty, saw_gitlink.load(Ordering::Relaxed), parallel_batch)
    }

    pub(crate) fn lower_bound(&self, target: &[u8]) -> usize {
        self.rows.partition_point(|&row| {
            let start = row.path as usize;
            &self.data[start..start + row.path_len as usize] < target
        })
    }

    pub(crate) fn stage_zero(&self, target: &[u8]) -> Option<IndexEntry> {
        let pos = self.lower_bound(target);
        (pos < self.rows.len() && self.path(pos) == target)
            .then(|| self.entry(pos))
            .flatten()
    }

    pub(crate) fn directory_range(&self, directory: &[u8]) -> (usize, usize) {
        if directory.is_empty() {
            return (0, self.rows.len());
        }
        let prefix = [directory, b"/"].concat();
        let start = self.lower_bound(&prefix);
        let len = self.rows[start..].partition_point(|&row| {
            let s = row.path as usize;
            self.data[s..s + row.path_len as usize].starts_with(&prefix)
        });
        (start, start + len)
    }

    pub(crate) fn extension(&self, signature: &[u8; 4]) -> Option<&'a [u8]> {
        let mut found = None;
        let mut rest = self.data.get(self.extensions.0..self.extensions.1)?;
        while let Some((head, tail)) = rest.split_at_checked(8) {
            let size = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
            let (payload, next) = tail.split_at_checked(size)?;
            rest = next;
            if &head[..4] == signature {
                if found.is_some() {
                    return None;
                }
                found = Some(payload);
            }
        }
        found
    }

    pub(crate) fn cache_tree(&self) -> Option<CacheTree<'a>> {
        self.extension(b"TREE")
            .and_then(|data| CacheTree::parse(data, self.hash))
    }

    /// O(1) check of whether the root `TREE` cache-tree entry is valid, covers
    /// every index entry, and matches `root`, without parsing child tree nodes.
    #[cfg(not(target_os = "macos"))]
    pub(crate) fn root_cache_tree_matches(&self, root: ObjectId) -> bool {
        let Some(data) = self.extension(b"TREE") else {
            return false;
        };
        // Root node always starts with empty name `\0`, followed by
        // `<entry_count> <subtree_count>\n<oid_bytes>`.
        let Some(rest) = data.strip_prefix(b"\0") else {
            return false;
        };
        let Some(space) = rest.iter().position(|&b| b == b' ') else {
            return false;
        };
        let Some(count) = parse_count(&rest[..space]) else {
            return false;
        };
        if count < 0 || usize::try_from(count).ok() != Some(self.rows.len()) {
            return false;
        }
        let rest = &rest[space + 1..];
        let Some(nl) = rest.iter().position(|&b| b == b'\n') else {
            return false;
        };
        let width = self.hash.byte_len();
        rest.get(nl + 1..nl + 1 + width) == Some(root.as_bytes())
    }
}

/// Fast strict subset of `validate_path` for common printable ASCII paths on
/// Unix (rejects empty, leading/trailing `/`, `//`, any `.`-prefixed component
/// including `.`/`..`/`.git`, `~`, `\`, spaces, control bytes, and non-ASCII,
/// delegating all such paths to full `validate_path`).
#[inline]
fn is_fast_plain_path(path: &[u8]) -> bool {
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
    #[cfg(unix)]
    {
        if path.is_empty() || path[0] == b'/' || path[0] == b'.' || path[path.len() - 1] == b'/' {
            return false;
        }
        let mut prev = 0u8;
        for &b in path {
            if !(0x21..=0x7e).contains(&b)
                || b == b'\\'
                || b == b'~'
                || (prev == b'/' && (b == b'/' || b == b'.'))
            {
                return false;
            }
            prev = b;
        }
        true
    }
}

/// Read `.git/index` once and overlap full cryptographic checksum verification
/// on one background thread (starting from byte 0) with `work` on the calling
/// thread. Returns `Ok(None)` when the index is missing, small, non-v2, or
/// requires the full `IndexView` path; checksum errors always outrank every
/// error or result from `work`.
pub(crate) fn with_verified_v2_index<R>(
    git: &crate::fsx::Anchor,
    hash: HashKind,
    work: impl FnOnce(&BorrowedV2Index<'_>) -> Result<R, Error>,
) -> Result<Option<R>, Error> {
    with_verified_v2_index_mtime(git, hash, |v2, _modified| work(v2).map(Some))
}

/// Like [`with_verified_v2_index`], also passing the index file's modification
/// timestamp and letting `work` return `Ok(None)` to fall back cleanly to the
/// canonical `IndexView` path (after checksum verification still succeeds).
pub(crate) fn with_verified_v2_index_mtime<R>(
    git: &crate::fsx::Anchor,
    hash: HashKind,
    work: impl FnOnce(&BorrowedV2Index<'_>, std::time::SystemTime) -> Result<Option<R>, Error>,
) -> Result<Option<R>, Error> {
    use std::io::Read;
    const MIN_OVERLAP_BYTES: usize = 64 * 1024;
    if crate::diff::failpoint_active() {
        return Ok(None);
    }
    let crate::fsx::OpenRegular::File(mut file, meta) = git.open_regular(b"index")? else {
        return Ok(None);
    };
    let Ok(len) = usize::try_from(meta.len) else {
        return Ok(None);
    };
    if !(MIN_OVERLAP_BYTES..=u32::MAX as usize).contains(&len) {
        return Ok(None);
    }
    let Ok(secs) = u64::try_from(meta.mtime.0) else {
        return Ok(None);
    };
    let modified = std::time::UNIX_EPOCH + std::time::Duration::new(secs, meta.mtime.1);
    let width = hash.byte_len();
    if len < 12 + width {
        return Ok(None);
    }
    let body_len = len - width;
    // Exact-sized buffer avoids `read_to_end`'s EOF reallocation doubling RAM.
    // For >= 512 KiB indexes, pipeline 256 KiB chunk reads into the background
    // checksum thread starting at byte 0 so SHA-1DC finishes ~1.5-2ms earlier.
    let mut data = vec![0u8; len];
    const PIPELINE_MIN: usize = 512 * 1024;
    const CHUNK: usize = 256 * 1024;
    let (pre_hasher, pre_done) = if len >= PIPELINE_MIN {
        use std::sync::atomic::{AtomicBool, Ordering};
        let half = (body_len / 2).div_ceil(CHUNK) * CHUNK;
        let split = half.min(body_len);
        let (head, tail) = data.split_at_mut(split);
        let stop = AtomicBool::new(false);
        let mut read_ok = true;
        let hashed = std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel::<&[u8]>();
            let stop_ref = &stop;
            let hasher_handle = std::thread::Builder::new()
                .name("rgit-index-checksum".into())
                .spawn_scoped(scope, move || {
                    let mut hasher = crate::store::loose::Checksum::new(hash);
                    let mut done = 0usize;
                    for chunk in rx {
                        hasher.update(chunk);
                        done += chunk.len();
                        if stop_ref.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    (hasher, done)
                })
                .ok();
            for chunk in head.chunks_mut(CHUNK) {
                if file.read_exact(chunk).is_err() {
                    read_ok = false;
                    break;
                }
                let _ = tx.send(&*chunk);
            }
            if read_ok && file.read_exact(tail).is_err() {
                read_ok = false;
            }
            stop.store(true, Ordering::Relaxed);
            drop(tx);
            hasher_handle.and_then(|h| h.join().ok())
        });
        if !read_ok {
            return Ok(None);
        }
        match hashed {
            Some((h, d)) => (Some(h), d),
            None => (None, 0),
        }
    } else {
        if file.read_exact(&mut data).is_err() {
            return Ok(None);
        }
        (None, 0)
    };
    let mut extra = [0u8; 1];
    if file.read(&mut extra)? != 0 {
        return Ok(None);
    }
    if data.get(..8) != Some(b"DIRC\0\0\0\x02".as_slice()) {
        return Ok(None);
    }
    let data_ref = data.as_slice();
    let finish_checksum = move |data_ref: &[u8]| -> Result<(), Error> {
        let (body, stored) = rgit_kernel::index::split_checksum(data_ref, hash)?;
        if stored.as_bytes().iter().any(|&b| b != 0) {
            let computed = match pre_hasher {
                Some(mut hasher) => {
                    hasher.update(&body[pre_done..]);
                    hasher.finish()?
                }
                None => crate::inspection::hash_bytes(hash, body)?.oid(),
            };
            rgit_kernel::index::verify_checksum(stored, computed)?;
        }
        Ok(())
    };
    let (checksum_res, work_res) = std::thread::scope(|scope| {
        let mut finish_opt = Some(finish_checksum);
        let checksum_handle = finish_opt.take().and_then(|f| {
            std::thread::Builder::new()
                .name("rgit-index-checksum".into())
                .spawn_scoped(scope, move || f(data_ref))
                .ok()
        });
        let work_res = match BorrowedV2Index::parse(data_ref, hash) {
            Some(index) => work(&index, modified),
            None => Ok(None),
        };
        let checksum_res = match checksum_handle {
            Some(handle) => handle.join().unwrap_or_else(|_| {
                Err(crate::inspection::store_corrupt(
                    "index checksum thread failed",
                ))
            }),
            None => crate::store::index::verify_checksum(data_ref, hash),
        };
        (checksum_res, work_res)
    });
    // A damaged index outranks whatever it led to.
    checksum_res?;
    work_res
}

/// Same as [`head_view`], operating directly on a validated [`BorrowedV2Index`].
pub(crate) fn head_view_v2(
    objects: &mut InspectionObjects,
    root: ObjectId,
    hash: HashKind,
    index: &BorrowedV2Index<'_>,
    cache: Option<&CacheTree<'_>>,
    policy: crate::bomb_guard::BombGuardPolicy,
) -> Result<HeadView, Error> {
    let shared_range_v2 = |cache: &CacheTree<'_>,
                           node: usize,
                           directory: &[u8],
                           id: ObjectId|
     -> Option<(usize, usize)> {
        let (count, cached) = cache.nodes.get(node)?.valid?;
        if cached != id {
            return None;
        }
        let (start, end) = index.directory_range(directory);
        (end - start == count).then_some((start, end))
    };
    let mut view = HeadView::empty();
    let root_node = cache.filter(|cache| !cache.nodes.is_empty()).map(|_| 0);
    if let (Some(cache), Some(node)) = (cache, root_node)
        && let Some(range) = shared_range_v2(cache, node, b"", root)
        && !objects.is_replaced(root)?
    {
        view.shared.push(range);
        return Ok(view);
    }
    let mut pending = vec![(Vec::new(), root, root_node, 0)];
    let mut guard = crate::bomb_guard::DagTracker::new(policy, "status");
    let mut visited = 0u32;
    let mut trees_read = 0usize;
    let push_shared = |shared: &mut Vec<(usize, usize)>, range: (usize, usize)| {
        if range.0 < range.1 {
            if let Some(last) = shared.last_mut()
                && last.1 == range.0
            {
                last.1 = range.1;
            } else {
                shared.push(range);
            }
        }
    };
    while let Some((directory, id, node, depth)) = pending.pop() {
        if depth >= 128 {
            return Err(Error::UnsupportedCapability("tree plumbing depth limit"));
        }
        trees_read += 1;
        if trees_read == 8 {
            objects.expect_long_walk();
        }
        let (actual, data) = objects.read(id)?;
        if actual != ObjectKind::Tree {
            return Err(Error::UnexpectedKind {
                expected: ObjectKind::Tree,
                actual,
            });
        }
        let children = match (cache, node) {
            (Some(cache), Some(node)) => cache.child_index(node),
            _ => Vec::new(),
        };
        let (dir_start, dir_end) = index.directory_range(&directory);
        let prefix_len = if directory.is_empty() {
            0
        } else {
            directory.len() + 1
        };
        let mut idx_pos = dir_start;
        let rows = decode_tree(&data, hash)?;
        for row in rows {
            visited = visited
                .checked_add(1)
                .ok_or(Error::UnsupportedCapability("tree plumbing entry limit"))?;
            guard.charge_entries(1)?;
            if row.mode == tree::TreeMode::Tree {
                let path = crate::status::join(&directory, row.name);
                validate_path(&path)?;
                let child = children
                    .binary_search_by(|(name, _)| name.cmp(&row.name))
                    .ok()
                    .and_then(|found| children.get(found))
                    .map(|&(_, child)| child);
                let child_id: ObjectId = row.oid.into();
                if let (Some(c), Some(n)) = (cache, child)
                    && let Some(range) = shared_range_v2(c, n, &path, child_id)
                    && !objects.is_replaced(child_id)?
                {
                    push_shared(&mut view.shared, range);
                    continue;
                }
                let allow_root_preflight = cache.is_none() || index.len() == 0;
                guard.on_tree_edge(root, child_id, hash, allow_root_preflight, &mut |oid| {
                    let (kind, bytes) = objects.read(oid)?;
                    if kind != ObjectKind::Tree {
                        return Err(Error::UnexpectedKind {
                            expected: ObjectKind::Tree,
                            actual: kind,
                        });
                    }
                    Ok(bytes)
                })?;
                crate::bomb_guard::try_reserve_entries(&mut pending, 1, "status")?;
                pending.push((path, child_id, child, depth + 1));
            } else {
                while idx_pos < dir_end && &index.path(idx_pos)[prefix_len..] < row.name {
                    idx_pos += 1;
                }
                if idx_pos < dir_end && &index.path(idx_pos)[prefix_len..] == row.name {
                    let expected_mode = tree_mode_bits(row.mode);
                    let expected_id: ObjectId = row.oid.into();
                    if index.mode(idx_pos) == expected_mode && index.id(idx_pos) == expected_id {
                        validate_path(row.name)?;
                        push_shared(&mut view.shared, (idx_pos, idx_pos + 1));
                        idx_pos += 1;
                        continue;
                    }
                }
                let path = crate::status::join(&directory, row.name);
                validate_path(&path)?;
                crate::bomb_guard::try_reserve_entries(&mut view.entries, 1, "status")?;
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
    if view.shared.len() > 1 {
        let mut write = 0usize;
        for read in 1..view.shared.len() {
            let next = view.shared[read];
            if view.shared[write].1 == next.0 {
                view.shared[write].1 = next.1;
            } else {
                write += 1;
                view.shared[write] = next;
            }
        }
        view.shared.truncate(write + 1);
    }
    Ok(view)
}

/// Staged changes between `head_entries` and the stage-zero rows of a
/// [`BorrowedV2Index`] outside the ranges already proven identical to HEAD.
pub(crate) fn staged_against_v2(
    head_entries: &[IndexEntry],
    index: &BorrowedV2Index<'_>,
    positions: impl IntoIterator<Item = usize>,
) -> Vec<(Vec<u8>, u8)> {
    let mut head_iter = head_entries.iter().peekable();
    let mut staged = Vec::new();
    for pos in positions {
        let path = index.path(pos);
        while let Some(old) = head_iter.next_if(|entry| entry.path.as_slice() < path) {
            staged.push((old.path.clone(), b'D'));
        }
        if let Some(old) = head_iter.next_if(|entry| entry.path.as_slice() == path) {
            let mode = index.mode(pos);
            let id = index.id(pos);
            if old.mode != mode || old.id != id {
                let code = if old.mode & 0o170000 != mode & 0o170000 {
                    b'T'
                } else {
                    b'M'
                };
                staged.push((path.to_vec(), code));
            }
        } else {
            staged.push((path.to_vec(), b'A'));
        }
    }
    for old in head_iter {
        staged.push((old.path.clone(), b'D'));
    }
    staged
}

#[cfg(test)]
impl CacheTree<'_> {
    /// Full paths, entry counts and IDs of the valid nodes.
    fn valid_paths(&self) -> Vec<(Vec<u8>, usize, ObjectId)> {
        let mut out = Vec::new();
        let mut stack: Vec<(usize, Vec<u8>)> = Vec::new();
        for (position, node) in self.nodes.iter().enumerate() {
            while stack.last().is_some_and(|&(end, _)| end <= position) {
                stack.pop();
            }
            let path = match stack.last() {
                Some((_, parent)) => crate::status::join(parent, node.name),
                None => Vec::new(),
            };
            if let Some((count, id)) = node.valid {
                out.push((path.clone(), count, id));
            }
            stack.push((node.end, path));
        }
        out.sort();
        out
    }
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
        let valid = tree.valid_paths();
        let keys: Vec<_> = valid.iter().map(|(path, _, _)| path.clone()).collect();
        assert_eq!(keys, [b"".to_vec(), b"a/b".to_vec(), b"c".to_vec()]);
        assert_eq!(valid[1].1, 1);
        let root: Vec<_> = tree
            .child_index(0)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(root, [b"a".as_slice(), b"c"]);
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
        // Repeated sibling names make a path ambiguous.
        let mut repeated = b"\x00-1 2\n".to_vec();
        repeated.extend(b"a\x001 0\n");
        repeated.extend(oid(6));
        repeated.extend(b"a\x00-1 0\n");
        assert!(CacheTree::parse(&repeated, HashKind::Sha1).is_none());
        Ok(())
    }

    /// The cache-tree computed from index rows names the trees `write-tree`
    /// would write, in preorder, and skips directories with conflicts.
    #[test]
    fn from_index_matches_written_trees() -> Result<(), Box<dyn std::error::Error>> {
        let id = |byte: u8| ObjectId::Sha1([byte; 20]);
        let entry = |path: &[u8], stage: u32| IndexEntry {
            path: path.to_vec(),
            mode: 0o100644,
            id: id(path.len() as u8),
            stage,
            assume_unchanged: false,
            skip_worktree: false,
            intent_to_add: false,
        };
        let rows = [
            entry(b"a/b/c", 0),
            entry(b"a/d", 0),
            entry(b"e/f", 1),
            entry(b"e/f", 2),
            entry(b"g", 0),
        ];
        let view = crate::store::index::view_of(&rows, HashKind::Sha1)?;
        let tree = CacheTree::from_index(&view, HashKind::Sha1)?;
        let valid = tree.valid_paths();
        let paths: Vec<_> = valid
            .iter()
            .map(|(path, count, _)| (path.clone(), *count))
            .collect();
        assert_eq!(paths, [(b"a".to_vec(), 2), (b"a/b".to_vec(), 1)]);
        let tree_of = |entries: &[(&[u8], &[u8], ObjectId)]| -> Result<ObjectId, Error> {
            let mut data = Vec::new();
            for (mode, name, id) in entries {
                data.extend_from_slice(mode);
                data.push(b' ');
                data.extend_from_slice(name);
                data.push(0);
                data.extend_from_slice(id.as_bytes());
            }
            crate::write::hash_object(HashKind::Sha1, ObjectKind::Tree, &data)
        };
        let b = tree_of(&[(b"100644", b"c", id(5))])?;
        let a = tree_of(&[(b"40000", b"b", b), (b"100644", b"d", id(3))])?;
        assert_eq!(valid[0].2, a);
        assert_eq!(valid[1].2, b);
        let names: Vec<_> = tree
            .child_index(0)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, [b"a".as_slice(), b"e"]);
        Ok(())
    }

    #[test]
    fn shared_ranges_answer_membership_and_lookup() -> Result<(), Box<dyn std::error::Error>> {
        let entry = |path: &[u8]| IndexEntry {
            path: path.to_vec(),
            mode: 0o100644,
            id: ObjectId::Sha1([7; 20]),
            stage: 0,
            assume_unchanged: false,
            skip_worktree: false,
            intent_to_add: false,
        };
        let rows = [entry(b"a/x"), entry(b"a/y"), entry(b"b"), entry(b"c/z")];
        let index = crate::store::index::view_of(&rows, HashKind::Sha1)?;
        assert!(index.fully_staged());
        // An otherwise matching root must never hide an unmerged or
        // intent-to-add entry, even at the very end of the range.
        let tree = CacheTree::from_index(&index, HashKind::Sha1)?;
        let (_, root) = tree.nodes[0].valid.ok_or("missing root")?;
        assert_eq!(shared_range(&tree, 0, b"", root, &index), Some((0, 4)));
        for stage in [0, 1, 2, 3] {
            let mut changed = rows.clone();
            changed[3].stage = stage;
            changed[3].intent_to_add = stage == 0;
            let other = crate::store::index::view_of(&changed, HashKind::Sha1)?;
            assert!(!other.fully_staged());
            assert_eq!(shared_range(&tree, 0, b"", root, &other), None);
        }
        let view = HeadView {
            entries: vec![entry(b"b")],
            shared: vec![(0, 2), (3, 4)],
        };
        let shared: Vec<_> = (0..4).map(|i| view.is_shared(i)).collect();
        assert_eq!(shared, [true, true, false, true]);
        assert_eq!(view.outside_shared(4).collect::<Vec<_>>(), [2]);
        assert!(view.get(b"a/y", &index).is_some());
        assert!(view.get(b"b", &index).is_some());
        assert!(view.get(b"c/z", &index).is_some());
        assert!(view.get(b"a", &index).is_none());
        assert!(view.get(b"d", &index).is_none());
        Ok(())
    }
}
