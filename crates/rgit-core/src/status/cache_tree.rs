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
            Some(tree) => tree.repair_invalid(index, hash),
            None => Self::from_index(index, hash),
        }
    }

    /// Fill in invalid (`-1`) cache-tree nodes in memory from `index` while
    /// preserving valid subtrees verbatim. This avoids re-reading unchanged
    /// HEAD trees from packs after `git add` invalidates ancestor chains.
    pub(crate) fn repair_invalid(
        self,
        index: &'a IndexView,
        hash: HashKind,
    ) -> Result<Self, Error> {
        if self.nodes.is_empty()
            || index.len() == 0
            || self.nodes.iter().all(|node| node.valid.is_some())
        {
            return Ok(self);
        }
        fn is_in_dir(path: &[u8], dir: &[u8]) -> bool {
            path.len() > dir.len() && path.starts_with(dir) && path[dir.len()] == b'/'
        }
        struct Level<'a> {
            path: &'a [u8],
            node: usize,
            start: usize,
            data: Vec<u8>,
            valid: bool,
            parsed_children: Vec<(&'a [u8], usize)>,
        }
        fn close<'a>(
            stack: &mut Vec<Level<'a>>,
            end: usize,
            hash: HashKind,
            nodes: &mut [Node<'a>],
            next: usize,
        ) -> Result<(), Error> {
            let Some(level) = stack.pop() else {
                return Ok(());
            };
            let id = level
                .valid
                .then(|| crate::write::hash_object(hash, ObjectKind::Tree, &level.data))
                .transpose()?;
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

        let mut nodes = Vec::with_capacity(self.nodes.len());
        nodes.push(Node {
            name: b"",
            valid: None,
            end: 0,
        });
        let mut stack = vec![Level {
            path: b"",
            node: 0,
            start: 0,
            data: Vec::new(),
            valid: true,
            parsed_children: self.child_index(0),
        }];
        let mut pos = 0usize;
        'outer: while pos < index.len() {
            let Some(entry) = index.get(pos) else {
                break;
            };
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
                close(&mut stack, pos, hash, &mut nodes, next)?;
            }
            let open = stack.last().map_or(0, |level| level.path.len());
            if directory.len() > open {
                let start = if open == 0 { 0 } else { open + 1 };
                let mut end = start;
                for component in directory[start..].split(|&byte| byte == b'/') {
                    end += component.len();
                    let sub_dir = &directory[..end];
                    let child_parsed = stack.last().and_then(|parent| {
                        parent
                            .parsed_children
                            .binary_search_by(|(child_name, _)| child_name.cmp(&component))
                            .ok()
                            .and_then(|idx| parent.parsed_children.get(idx))
                            .map(|&(_, child)| child)
                    });
                    if let Some(cp) = child_parsed
                        && let Some((count, id)) = self.nodes[cp].valid
                        && count > 0
                    {
                        let skip_end = pos.saturating_add(count);
                        if skip_end <= index.len()
                            && is_in_dir(index.path(skip_end - 1), sub_dir)
                            && (skip_end == index.len()
                                || !is_in_dir(index.path(skip_end), sub_dir))
                            && (index.fully_staged()
                                || (pos..skip_end).all(|p| {
                                    index.stage(p) == 0
                                        && index.mode(p) & 0o170000 != 0o040000
                                        && !index.intent_to_add(p)
                                }))
                        {
                            let base = nodes.len();
                            let p_end = self.nodes[cp].end;
                            for n in &self.nodes[cp..p_end] {
                                nodes.push(Node {
                                    name: n.name,
                                    valid: n.valid,
                                    end: base + (n.end - cp),
                                });
                            }
                            if let Some(parent) = stack.last_mut()
                                && parent.valid
                            {
                                parent.data.extend_from_slice(b"40000 ");
                                parent.data.extend_from_slice(component);
                                parent.data.push(0);
                                parent.data.extend_from_slice(id.as_bytes());
                            }
                            pos = skip_end;
                            continue 'outer;
                        }
                    }
                    let parsed_children = child_parsed
                        .map(|cp| self.child_index(cp))
                        .unwrap_or_default();
                    stack.push(Level {
                        path: sub_dir,
                        node: nodes.len(),
                        start: pos,
                        data: Vec::new(),
                        valid: true,
                        parsed_children,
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
            pos += 1;
        }
        while !stack.is_empty() {
            let next = nodes.len();
            close(&mut stack, index.len(), hash, &mut nodes, next)?;
        }
        Ok(Self { nodes })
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
        (0..self.nodes.len()).all(|node| {
            names.clear();
            names.extend(self.children(node).map(|(name, _)| name));
            names.sort_unstable();
            names.windows(2).all(|pair| pair[0] != pair[1])
        })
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
/// below it.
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
    let mut pending = vec![(Vec::new(), root, root_node, 0)];
    let mut guard = crate::bomb_guard::DagTracker::new(policy, "status");
    let mut visited = 0u32;
    while let Some((directory, id, node, depth)) = pending.pop() {
        if depth >= 128 {
            return Err(Error::UnsupportedCapability("tree plumbing depth limit"));
        }
        if let (Some(cache), Some(node)) = (cache, node)
            && let Some(range) = shared_range(cache, node, &directory, id, index)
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
        let children = match (cache, node) {
            (Some(cache), Some(node)) => cache.child_index(node),
            _ => Vec::new(),
        };
        let rows = decode_tree(&data, hash)?;
        for row in rows {
            visited = visited
                .checked_add(1)
                .ok_or(Error::UnsupportedCapability("tree plumbing entry limit"))?;
            guard.charge_entries(1)?;
            let path = crate::status::join(&directory, row.name);
            validate_path(&path)?;
            if row.mode == tree::TreeMode::Tree {
                let child = children
                    .binary_search_by(|(name, _)| name.cmp(&row.name))
                    .ok()
                    .and_then(|found| children.get(found))
                    .map(|&(_, child)| child);
                let child_id: ObjectId = row.oid.into();
                // Skip DAG preflight if this child is already shared with the cache-tree.
                let is_shared_child = matches!(
                    (cache, child),
                    (Some(c), Some(n)) if shared_range(c, n, &path, child_id, index).is_some()
                );
                if !is_shared_child {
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
                }
                crate::bomb_guard::try_reserve_entries(&mut pending, 1, "status")?;
                pending.push((path, child_id, child, depth + 1));
            } else {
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
