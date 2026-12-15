//! Single-branch history edits on a linear suffix. Plan against the original
//! trees. Only a drop changes the checkout, so it uses normal rebase recovery.
use super::*;

pub enum HistoryEdit<'a> {
    Reword,
    RewordWithMessage(&'a [u8]),
    Drop,
    Fixup,
    Squash {
        message: Option<&'a [u8]>,
    },
    Split(&'a [u8]),
    SplitSpec {
        paths: &'a [Vec<u8>],
        hunks: Option<&'a str>,
        first_message: Option<&'a [u8]>,
        second_message: Option<&'a [u8]>,
    },
}

enum HunkSelection {
    Global(BTreeSet<usize>),
    ByPath(BTreeMap<Vec<u8>, BTreeSet<usize>>),
}

const MAX_HUNK_INDEX: usize = 10_000;
const SPLIT_DIFF_LIMIT: usize = 64 * 1024 * 1024;

fn parse_hunk_ranges(spec: &str) -> Result<BTreeSet<usize>, Error> {
    let invalid = || Error::UnsupportedHistory("invalid hunk selection");
    let mut selected = BTreeSet::new();
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(invalid());
    }
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(invalid());
        }
        if let Some((start, end)) = part.split_once('-') {
            let start: usize = start.trim().parse().map_err(|_| invalid())?;
            let end: usize = end.trim().parse().map_err(|_| invalid())?;
            if start == 0 || end < start || end > MAX_HUNK_INDEX {
                return Err(invalid());
            }
            for index in start..=end {
                selected.insert(index);
            }
        } else {
            let index: usize = part.parse().map_err(|_| invalid())?;
            if index == 0 || index > MAX_HUNK_INDEX {
                return Err(invalid());
            }
            selected.insert(index);
        }
    }
    if selected.is_empty() {
        return Err(invalid());
    }
    Ok(selected)
}

fn parse_hunk_spec(spec: &str) -> Result<HunkSelection, Error> {
    let invalid = || Error::UnsupportedHistory("invalid hunk selection");
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(invalid());
    }
    if trimmed.contains(':') {
        let mut by_path = BTreeMap::<Vec<u8>, BTreeSet<usize>>::new();
        for entry in trimmed.split(';') {
            let entry = entry.trim();
            if entry.is_empty() {
                return Err(invalid());
            }
            let (path, ranges) = entry.rsplit_once(':').ok_or_else(invalid)?;
            let path = path.trim();
            if path.is_empty() {
                return Err(invalid());
            }
            let parsed = parse_hunk_ranges(ranges)?;
            by_path
                .entry(path.as_bytes().to_vec())
                .or_default()
                .extend(parsed);
        }
        if by_path.is_empty() {
            return Err(invalid());
        }
        Ok(HunkSelection::ByPath(by_path))
    } else {
        Ok(HunkSelection::Global(parse_hunk_ranges(trimmed)?))
    }
}

fn split_unified_hunks(diff: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut header = Vec::new();
    let mut hunks = Vec::<Vec<u8>>::new();
    for line in diff.split_inclusive(|&byte| byte == b'\n') {
        if line.starts_with(b"@@ ") {
            hunks.push(line.to_vec());
        } else if let Some(current) = hunks.last_mut() {
            current.extend_from_slice(line);
        } else {
            header.extend_from_slice(line);
        }
    }
    (header, hunks)
}

fn build_split_tree(
    history: &History<'_>,
    base: &Tree,
    target_tree: &Tree,
    paths: &[Vec<u8>],
    hunks: Option<&str>,
) -> Result<(Tree, BTreeMap<Oid, Vec<u8>>), Error> {
    use crate::diff::{Version, render_patch};

    let changed = changed_paths(base, target_tree);
    let matched: Vec<Vec<u8>> = if paths.is_empty() {
        changed.into_iter().collect()
    } else {
        let specs = crate::pathspec::Pathspecs::new(paths)?;
        changed.into_iter().filter(|p| specs.select(p)).collect()
    };

    let mut first = base.clone();
    let mut new_blobs = BTreeMap::new();

    let Some(hunk_spec) = hunks else {
        for path in matched {
            if let Some(&leaf) = target_tree.get(&path) {
                first.insert(path, leaf);
            } else {
                first.remove(&path);
            }
        }
        return Ok((first, new_blobs));
    };

    let selection = parse_hunk_spec(hunk_spec)?;
    let mut global_index = 0usize;
    let mut matched_global = BTreeSet::new();
    let mut matched_paths = BTreeMap::<Vec<u8>, BTreeSet<usize>>::new();
    let mut budget = SPLIT_DIFF_LIMIT;

    for path in &matched {
        let old_leaf = base.get(path).copied();
        let new_leaf = target_tree.get(path).copied();
        let path_targets = match &selection {
            HunkSelection::Global(_) => None,
            HunkSelection::ByPath(map) => {
                let Some(set) = map.get(path) else {
                    continue;
                };
                Some(set)
            }
        };

        let mut take_hunk = |local_index: usize| -> bool {
            match (&selection, path_targets) {
                (HunkSelection::Global(set), None) => {
                    global_index += 1;
                    if set.contains(&global_index) {
                        matched_global.insert(global_index);
                        return true;
                    }
                }
                (_, Some(set)) if set.contains(&local_index) => {
                    matched_paths
                        .entry(path.clone())
                        .or_default()
                        .insert(local_index);
                    return true;
                }
                _ => {}
            }
            false
        };

        match (old_leaf, new_leaf) {
            (None, Some(leaf)) => {
                if take_hunk(1) {
                    first.insert(path.clone(), leaf);
                }
            }
            (Some(_), None) => {
                if take_hunk(1) {
                    first.remove(path);
                }
            }
            (Some(old), Some(new)) => {
                if !matches!(old.mode, 0o100644 | 0o100755)
                    || !matches!(new.mode, 0o100644 | 0o100755)
                {
                    return Err(Error::UnsupportedCapability(
                        "hunk split requires regular files",
                    ));
                }
                let old_data = history.db.read(old.oid)?.data;
                let new_data = history.db.read(new.oid)?.data;
                if old_data.contains(&0) || new_data.contains(&0) {
                    return Err(Error::UnsupportedCapability("hunk split on binary file"));
                }
                let old_ver = Version {
                    mode: old.mode,
                    id: old.oid.into(),
                    data: old_data.clone(),
                };
                let new_ver = Version {
                    mode: new.mode,
                    id: new.oid.into(),
                    data: new_data,
                };
                let mut diff = Vec::new();
                render_patch(&mut diff, path, Some(&old_ver), Some(&new_ver))?;
                budget = budget
                    .checked_sub(diff.len())
                    .ok_or(WorkflowError::Limit("history split patch"))?;
                let (header, file_hunks) = split_unified_hunks(&diff);
                if file_hunks.is_empty() {
                    // Mode-only change counts as one selectable change.
                    if take_hunk(1) {
                        first.insert(path.clone(), new);
                    }
                    continue;
                }
                let mut selected_hunks = Vec::new();
                for (offset, hunk_bytes) in file_hunks.iter().enumerate() {
                    if take_hunk(offset + 1) {
                        selected_hunks.push(hunk_bytes.as_slice());
                    }
                }
                if selected_hunks.is_empty() {
                    continue;
                }
                if selected_hunks.len() == file_hunks.len() {
                    first.insert(path.clone(), new);
                } else {
                    let mut filtered = header;
                    for hunk_bytes in selected_hunks {
                        filtered.extend_from_slice(hunk_bytes);
                    }
                    let parsed = crate::patch_exchange::parse(&filtered, 1, false)?;
                    let patch = parsed
                        .first()
                        .ok_or(WorkflowError::Malformed("history split patch"))?;
                    let edited = patch.edit(&old_data, path)?;
                    let oid =
                        crate::write::hash_object(history.local.hash(), ObjectKind::Blob, &edited)?
                            .oid();
                    new_blobs.insert(oid, edited);
                    first.insert(
                        path.clone(),
                        Leaf {
                            oid,
                            mode: new.mode,
                        },
                    );
                }
            }
            (None, None) => {}
        }
    }

    match &selection {
        HunkSelection::Global(requested) => {
            if requested != &matched_global {
                return Err(Error::UnsupportedHistory("hunk index out of range"));
            }
        }
        HunkSelection::ByPath(requested) => {
            for (path, set) in requested {
                if matched_paths.get(path) != Some(set) {
                    return Err(Error::UnsupportedHistory("hunk index out of range"));
                }
            }
        }
    }

    Ok((first, new_blobs))
}

impl Repository {
    pub fn edit_history(
        &self,
        revision: &[u8],
        edit: HistoryEdit<'_>,
        request: &CommitRequest,
        runner: &dyn Runner,
        dry_run: bool,
    ) -> Result<(Vec<u8>, ObjectId, ObjectId), Error> {
        let mut updates =
            self.edit_history_refs(revision, edit, false, request, runner, dry_run)?;
        updates
            .drain(..1)
            .next()
            .ok_or_else(|| WorkflowError::Malformed("history update").into())
    }

    pub fn edit_history_refs(
        &self,
        revision: &[u8],
        edit: HistoryEdit<'_>,
        update_branches: bool,
        request: &CommitRequest,
        runner: &dyn Runner,
        dry_run: bool,
    ) -> Result<Vec<(Vec<u8>, ObjectId, ObjectId)>, Error> {
        let mut history = History::open_projected(self, request)?;
        history.sequence = Some(runner);
        let (head, tip) = history.start_head()?;
        let target = history.local.resolve_commit(revision)?;
        let parent = single_parent(&history.db, target)?;
        let index = IndexSnapshot::read(&history.local.git)?;
        let original = history.local.tree(Some(tip))?;
        let staged = history.indexed(&index)?;
        let fixup = matches!(edit, HistoryEdit::Fixup);
        if !fixup {
            history.clean(&original, &index)?;
        } else if staged == original {
            return Err(Error::UnsupportedHistory(
                "nothing to fixup: no staged changes",
            ));
        }
        let mut suffix = Vec::new();
        let mut cursor = tip;
        while cursor != target {
            if suffix.len() >= 10_000 {
                return Err(WorkflowError::Limit("history commits").into());
            }
            suffix.push(cursor);
            cursor = single_parent(&history.db, cursor)?.ok_or(Error::UnsupportedHistory(
                "commit is not an ancestor of HEAD",
            ))?;
        }
        let target_tree = history.local.tree(Some(target))?;
        let base = history.local.tree(parent)?;
        let mut delta = Tree::new();
        let mut remove = BTreeSet::new();
        let mut split = None;
        let mut split_blobs = BTreeMap::new();
        let mut squash_base = None;
        match &edit {
            HistoryEdit::Reword | HistoryEdit::RewordWithMessage(_) => {}
            HistoryEdit::Drop | HistoryEdit::Fixup => {
                let (from, to) = if fixup {
                    (&original, &staged)
                } else {
                    (&target_tree, &base)
                };
                for path in changed_paths(from, to) {
                    if let Some(&leaf) = to.get(&path) {
                        delta.insert(path, leaf);
                    } else {
                        remove.insert(path);
                    }
                }
                // A path changed again in the suffix needs a three-way
                // replay. Refuse before publishing any partial replacement.
                for &id in suffix.iter().chain([&target]) {
                    let tree = history.local.tree(Some(id))?;
                    for path in delta.keys().chain(&remove) {
                        if tree.get(path) != from.get(path) {
                            return Err(WorkflowError::ChangedPath(path.clone()).into());
                        }
                    }
                }
            }
            HistoryEdit::Squash { .. } => {
                let parent_id =
                    parent.ok_or(Error::UnsupportedHistory("cannot squash a root commit"))?;
                let grandparent = single_parent(&history.db, parent_id)?;
                squash_base = Some((parent_id, grandparent));
            }
            HistoryEdit::Split(path) => {
                let mut first = base.clone();
                if let Some(&leaf) = target_tree.get(*path) {
                    first.insert(path.to_vec(), leaf);
                } else {
                    first.remove(*path);
                }
                if first == base || first == target_tree {
                    return Err(Error::UnsupportedHistory("split commit is empty"));
                }
                validate_names(&history.local, first.keys().map(Vec::as_slice))?;
                split = Some(first);
            }
            HistoryEdit::SplitSpec { paths, hunks, .. } => {
                let (first, blobs) =
                    build_split_tree(&history, &base, &target_tree, paths, *hunks)?;
                if first == base || first == target_tree {
                    return Err(Error::UnsupportedHistory("split commit is empty"));
                }
                validate_names(&history.local, first.keys().map(Vec::as_slice))?;
                split = Some(first);
                split_blobs = blobs;
            }
        }

        // Write any new split blobs before trees and commits (ADR-0003).
        if !dry_run {
            for (expected, data) in &split_blobs {
                let written =
                    self.write_loose_object_at(&history.local.common, ObjectKind::Blob, data)?;
                if written.oid() != *expected {
                    return Err(WorkflowError::Malformed("history split blob hash").into());
                }
            }
        } else {
            // Even in dry-run, ensure split blobs exist if we write preview commits
            // (matching existing dry_run behavior of edit_history which computes real OIDs).
            for (expected, data) in &split_blobs {
                let written =
                    self.write_loose_object_at(&history.local.common, ObjectKind::Blob, data)?;
                if written.oid() != *expected {
                    return Err(WorkflowError::Malformed("history split blob hash").into());
                }
            }
        }

        let mut state = State::new(HistoryKind::Rebase, head.clone(), tip, vec![]);
        let mut rewritten = BTreeMap::<Oid, Oid>::new();
        let mut current = if let Some((parent_id, grandparent)) = squash_base {
            let parent_obj = read_commit(&history.db, parent_id)?;
            let target_obj = read_commit(&history.db, target)?;
            let mut change = request.clone();
            change.author = commit_author(&parent_obj.data)?;
            change.message = match &edit {
                HistoryEdit::Squash {
                    message: Some(explicit),
                } => explicit.to_vec(),
                HistoryEdit::Squash { message: None } => {
                    let parent_msg = commit_message(&parent_obj.data);
                    let target_msg = commit_message(&target_obj.data);
                    let combined = if target_msg.trim_ascii().is_empty() {
                        parent_msg.to_vec()
                    } else if parent_msg.trim_ascii().is_empty() {
                        target_msg.to_vec()
                    } else {
                        [
                            parent_msg.trim_ascii_end(),
                            b"\n\n",
                            target_msg.trim_ascii_end(),
                            b"\n",
                        ]
                        .concat()
                    };
                    history.edited_message(&combined)?
                }
                _ => unreachable!(),
            };
            validate_names(&history.local, target_tree.keys().map(Vec::as_slice))?;
            for leaf in target_tree.values() {
                if leaf.mode != 0o160000 {
                    history.local.sync_object(leaf.oid)?;
                }
            }
            let tree = history.write_tree(&target_tree)?;
            state.root_replay = grandparent.is_none();
            state.current = grandparent.unwrap_or(tip);
            let squashed = history.write_commit(&state, tree, &[], &change)?.id.oid();
            rewritten.insert(parent_id, squashed);
            rewritten.insert(target, squashed);
            Some(squashed)
        } else {
            parent
        };

        if !matches!(edit, HistoryEdit::Drop | HistoryEdit::Squash { .. }) {
            suffix.push(target);
        }
        for id in suffix.into_iter().rev() {
            let mut tree = history.local.tree(Some(id))?;
            for path in &remove {
                tree.remove(path);
            }
            tree.extend(delta.iter().map(|(name, leaf)| (name.clone(), *leaf)));
            validate_names(&history.local, tree.keys().map(Vec::as_slice))?;
            let mut change =
                replay_change(&history.db, HistoryKind::Rebase, id, None)?.request(request);
            let is_split_target = id == target && split.is_some();
            let parts: Vec<Tree> = split.take().into_iter().chain([tree]).collect();
            for (part_idx, part) in parts.into_iter().enumerate() {
                if id == target {
                    match &edit {
                        HistoryEdit::Reword => {
                            change.message = history.edited_message(&change.message)?;
                        }
                        HistoryEdit::RewordWithMessage(msg) => {
                            change.message = msg.to_vec();
                        }
                        HistoryEdit::Split(_) => {
                            change.message = history.edited_message(&change.message)?;
                        }
                        HistoryEdit::SplitSpec {
                            first_message,
                            second_message,
                            ..
                        } if is_split_target => {
                            if part_idx == 0 {
                                if let Some(msg) = first_message {
                                    change.message = msg.to_vec();
                                } else {
                                    change.message = history.edited_message(&change.message)?;
                                }
                            } else if let Some(msg) = second_message {
                                change.message = msg.to_vec();
                            } else if first_message.is_none() {
                                change.message = history.edited_message(&change.message)?;
                            } else {
                                change.message =
                                    commit_message(&read_commit(&history.db, id)?.data).to_vec();
                            }
                        }
                        _ => {}
                    }
                }
                state.root_replay = current.is_none();
                state.current = current.unwrap_or(tip);
                for leaf in part.values() {
                    if leaf.mode != 0o160000 {
                        history.local.sync_object(leaf.oid)?;
                    }
                }
                let tree = history.write_tree(&part)?;
                let created = history.write_commit(&state, tree, &[], &change)?.id.oid();
                current = Some(created);
            }
            if let Some(created) = current {
                rewritten.insert(id, created);
            }
        }
        let new = current.ok_or(Error::UnsupportedHistory("cannot drop the only commit"))?;
        if matches!(edit, HistoryEdit::Drop)
            && let Some(parent_id) = parent
        {
            rewritten.insert(target, parent_id);
        }

        let reference = match &head {
            Head::Branch(name) => name.clone(),
            Head::Detached(_) => HEAD.to_vec(),
        };

        let mut sibling_updates = Vec::<(Vec<u8>, Oid, Oid)>::new();
        if update_branches {
            let checked_out = history.checked_out_refs()?;
            for entry in self
                .inner
                .query_refs(|name| name.starts_with(b"refs/heads/"), true)?
            {
                if entry.name == reference || checked_out.contains(&entry.name) {
                    continue;
                }
                let old_id = entry.oid;
                if let Some(&new_id) = rewritten.get(&old_id)
                    && new_id != old_id
                {
                    sibling_updates.push((entry.name, new_id, old_id));
                }
            }
            sibling_updates.sort_by(|a, b| a.0.cmp(&b.0));
        }

        let mut reported = vec![(reference, new.into(), tip.into())];
        for (name, new_id, old_id) in &sibling_updates {
            reported.push((name.clone(), (*new_id).into(), (*old_id).into()));
        }

        if !dry_run && (new != tip || !sibling_updates.is_empty()) {
            if matches!(edit, HistoryEdit::Drop) {
                let mut checkout = State::new(HistoryKind::Rebase, head, tip, vec![new]);
                checkout.onto = Some(new);
                checkout.rewrites = Some(Vec::new());
                history.begin(&mut checkout)?;
                if !sibling_updates.is_empty() {
                    let edits: Vec<RefEdit> = sibling_updates
                        .iter()
                        .map(|(name, new_id, old_id)| RefEdit {
                            name: name.clone(),
                            action: RefAction::Set((*new_id).into()),
                            expected: RefExpectation::MustEqual((*old_id).into()),
                        })
                        .collect();
                    let log = RefLog {
                        committer: request.committer.clone(),
                        message: b"rewritten by history".to_vec(),
                    };
                    self.edit_refs(&edits, &log, || {
                        failpoint("integration.history-before-sibling-refs")?;
                        Ok(true)
                    })?;
                }
            } else {
                let _guard = history.local.worktrees_lock()?;
                history.no_operation()?;
                let lock = LockFile::acquire_at(&history.local.git, b"index")?;
                index.confirm(&history.local.git)?;
                lock.confirm_ownership()?;
                let sibling_edits: Vec<RefEdit> = sibling_updates
                    .iter()
                    .map(|(name, new_id, old_id)| RefEdit {
                        name: name.clone(),
                        action: RefAction::Set((*new_id).into()),
                        expected: RefExpectation::MustEqual((*old_id).into()),
                    })
                    .collect();
                for (name, _, old_id) in &sibling_updates {
                    history.preflight_update_ref(name, *old_id)?;
                }
                let next = match &head {
                    Head::Branch(_) => head.clone(),
                    Head::Detached(_) => Head::Detached(new),
                };
                failpoint("integration.history-before-ref")?;
                if new != tip {
                    history.move_head(&head, tip, &next, new, None)?;
                }
                if !sibling_edits.is_empty() {
                    let log = RefLog {
                        committer: request.committer.clone(),
                        message: b"rewritten by history".to_vec(),
                    };
                    self.edit_refs(&sibling_edits, &log, || {
                        failpoint("integration.history-before-sibling-refs")?;
                        Ok(true)
                    })?;
                }
            }
        }
        Ok(reported)
    }
}
