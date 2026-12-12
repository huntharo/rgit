//! Single-branch history edits on a linear suffix. Plan against the original
//! trees. Only a drop changes the checkout, so it uses normal rebase recovery.
use super::*;

pub enum HistoryEdit<'a> {
    Reword,
    Drop,
    Fixup,
    Split(&'a [u8]),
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
        match edit {
            HistoryEdit::Reword => {}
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
            HistoryEdit::Split(path) => {
                let mut first = base.clone();
                if let Some(&leaf) = target_tree.get(path) {
                    first.insert(path.to_vec(), leaf);
                } else {
                    first.remove(path);
                }
                if first == base || first == target_tree {
                    return Err(Error::UnsupportedHistory("split commit is empty"));
                }
                validate_names(&history.local, first.keys().map(Vec::as_slice))?;
                split = Some(first);
            }
        }
        let mut state = State::new(HistoryKind::Rebase, head.clone(), tip, vec![]);
        let mut current = parent;
        if !matches!(edit, HistoryEdit::Drop) {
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
            for part in split.take().into_iter().chain([tree]) {
                if id == target && matches!(edit, HistoryEdit::Reword | HistoryEdit::Split(_)) {
                    change.message = history.edited_message(&change.message)?;
                }
                state.root_replay = current.is_none();
                state.current = current.unwrap_or(tip);
                for leaf in part.values() {
                    history.local.sync_object(leaf.oid)?;
                }
                let tree = history.write_tree(&part)?;
                current = Some(history.write_commit(&state, tree, None, &change)?.id.oid());
            }
        }
        let new = current.ok_or(Error::UnsupportedHistory("cannot drop the only commit"))?;
        let reference = match &head {
            Head::Branch(name) => name.clone(),
            Head::Detached(_) => HEAD.to_vec(),
        };
        if !dry_run && new != tip {
            if matches!(edit, HistoryEdit::Drop) {
                let mut checkout = State::new(HistoryKind::Rebase, head, tip, vec![new]);
                checkout.onto = Some(new);
                checkout.rewrites = Some(Vec::new());
                history.begin(&mut checkout)?;
            } else {
                let _guard = history.local.worktrees_lock()?;
                history.no_operation()?;
                let lock = LockFile::acquire_at(&history.local.git, b"index")?;
                index.confirm(&history.local.git)?;
                lock.confirm_ownership()?;
                let next = match &head {
                    Head::Branch(_) => head.clone(),
                    Head::Detached(_) => Head::Detached(new),
                };
                failpoint("integration.history-before-ref")?;
                history.move_head(&head, tip, &next, new, None)?;
            }
        }
        Ok((reference, new.into(), tip.into()))
    }
}
