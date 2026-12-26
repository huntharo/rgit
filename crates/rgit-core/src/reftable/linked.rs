//! A linked repository reads two independent update-index sequences. Select
//! records by namespace before sorting, never by comparing the two indices.
//! The common stack's private records belong to the main worktree.
use super::{
    Change, DIR, Error, FormatError, Header, LIST, Layer, LogChange, Plan, RefValue, Stack,
    StagedList, Table, failpoint, file, lock_layers, merge, read, split_log_key, stage_list,
};
use crate::{fsx::Anchor, store::refs::is_per_worktree, write::LockFile};

fn select(table: &mut Table, private: bool) -> Result<(), Error> {
    table
        .refs
        .retain(|row| is_per_worktree(&row.key) == private);
    let mut logs = Vec::new();
    for row in std::mem::take(&mut table.logs) {
        if is_per_worktree(split_log_key(&row.key)?.0) == private {
            logs.push(row);
        }
    }
    table.logs = logs;
    Ok(())
}

fn append(table: &mut Table, other: Table) {
    table.refs.extend(other.refs);
    table.logs.extend(other.logs);
    table.refs.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    table.logs.sort_unstable_by(|a, b| a.key.cmp(&b.key));
}

pub(super) fn view(mut common: Table, mut local: Table) -> Result<Table, Error> {
    select(&mut common, false)?;
    select(&mut local, true)?;
    common.header = Header::unaligned(
        common.header.hash,
        common.header.min.min(local.header.min),
        common.header.max.max(local.header.max),
    );
    append(&mut common, local);
    Ok(common)
}

fn locked_table(stack: &Stack, dir: &Anchor) -> Result<(Vec<Layer>, Table), Error> {
    let layers = stack.load(dir, &read(dir, LIST)?)?;
    let table = merge(&layers.iter().map(|layer| &layer.table).collect::<Vec<_>>())?
        .ok_or(Error::InvalidBatch)?;
    Ok((layers, table))
}

// Stage the entire list and its durable table before allowing either rename.
// Preserve the main worktree's private records verbatim, including tombstones.
fn stage<'a>(
    dir: &'a Anchor,
    lock: &mut LockFile<'_>,
    mut original: Table,
    mut edited: Table,
    private: bool,
) -> Result<Option<StagedList<'a>>, Error> {
    select(&mut edited, private)?;
    let mut visible = original.clone();
    select(&mut visible, private)?;
    if visible.refs == edited.refs && visible.logs == edited.logs {
        return Ok(None);
    }
    select(&mut original, !private)?;
    append(&mut edited, original);
    let bytes = file::encode(&edited)?;
    stage_list(dir, lock, &[], edited.header, bytes).map(Some)
}

fn stage_plan<'a>(
    dir: &'a Anchor,
    lock: &mut LockFile<'_>,
    plan: Option<&'a Plan<'_>>,
) -> Result<Option<StagedList<'a>>, Error> {
    plan.map(|plan| stage_list(dir, lock, &plan.prefix, plan.header, plan.bytes.as_slice()))
        .transpose()
}

// Separate directory renames cannot be atomic together. Publish shared
// branches before HEAD can refer to them. Never roll back a rename.
fn publish_pair(
    shared: LockFile<'_>,
    local: LockFile<'_>,
    shared_list: Option<StagedList<'_>>,
    local_list: Option<StagedList<'_>>,
    before_publish: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    if shared_list.is_some() || local_list.is_some() {
        shared.sync_content()?;
        local.sync_content()?;
        failpoint("reftable.table-written")?;
    }
    shared.confirm_ownership()?;
    local.confirm_ownership()?;
    before_publish()?;
    shared.confirm_ownership()?;
    local.confirm_ownership()?;
    if let Some(list) = shared_list {
        list.publish_synced(shared)?;
        failpoint("reftable.after-common")?;
    }
    if let Some(list) = local_list {
        list.publish_synced(local)?;
        failpoint("reftable.after-local")?;
    }
    Ok(())
}

impl Stack {
    pub(crate) fn for_worktree(
        common: &Anchor,
        git: &Anchor,
        hash: super::Hash,
    ) -> Result<Self, Error> {
        let mut stack = Self::open_at(common, hash)?;
        if common.id()? != git.id()? {
            stack.local = Some(Box::new(Self::open_at(git, hash)?));
        }
        Ok(stack)
    }

    // Take both list locks in common-first order before reading either
    // snapshot or acquiring compaction locks. Each stack uses its own
    // update sequence and the regular geometric compaction policy.
    pub(super) fn update_linked(
        &self,
        local: &Stack,
        changes: &[Change],
        logs: &[LogChange],
        checks: &[(Vec<u8>, Option<RefValue>)],
        scripting: Option<bool>,
        before_publish: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Option<u64>, Error> {
        let shared_dir = self.git.sub(DIR)?;
        let local_dir = local.git.sub(DIR)?;
        let mut shared_lock = self.lock(&shared_dir)?;
        let mut local_lock = local.lock(&local_dir)?;
        let (private, shared): (Vec<_>, Vec<_>) = changes
            .iter()
            .cloned()
            .partition(|c| is_per_worktree(&c.name));
        let (private_logs, shared_logs): (Vec<_>, Vec<_>) =
            logs.iter().cloned().partition(|c| is_per_worktree(&c.name));
        let (private_checks, shared_checks): (Vec<_>, Vec<_>) = checks
            .iter()
            .cloned()
            .partition(|(name, _)| is_per_worktree(name));
        let common = self.plan_update(
            &shared_dir,
            &shared,
            &shared_logs,
            &shared_checks,
            scripting,
        )?;
        let own = local.plan_update(
            &local_dir,
            &private,
            &private_logs,
            &private_checks,
            scripting,
        )?;
        let shared_list = stage_plan(&shared_dir, &mut shared_lock, common.as_ref())?;
        let local_list = stage_plan(&local_dir, &mut local_lock, own.as_ref())?;
        publish_pair(
            shared_lock,
            local_lock,
            shared_list,
            local_list,
            before_publish,
        )?;
        Ok(common.iter().chain(&own).map(|plan| plan.header.max).max())
    }

    pub(super) fn edit_linked(
        &self,
        local: &Stack,
        edit: impl FnOnce(&mut Table, u64) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let shared_dir = self.git.sub(DIR)?;
        let local_dir = local.git.sub(DIR)?;
        let mut shared_lock = self.lock(&shared_dir)?;
        let mut local_lock = local.lock(&local_dir)?;
        let (shared_layers, shared_table) = locked_table(self, &shared_dir)?;
        let (local_layers, local_table) = locked_table(local, &local_dir)?;
        let mut table = view(shared_table.clone(), local_table.clone())?;
        let next = table
            .header
            .max
            .checked_add(1)
            .ok_or(FormatError::UpdateRange)?;
        if !edit(&mut table, next)? {
            return Ok(());
        }
        table.header.max = next;
        let _shared_inputs = lock_layers(&shared_dir, &shared_layers)?;
        let _local_inputs = lock_layers(&local_dir, &local_layers)?;
        let shared_changed = stage(
            &shared_dir,
            &mut shared_lock,
            shared_table,
            table.clone(),
            false,
        )?;
        let local_changed = stage(&local_dir, &mut local_lock, local_table, table, true)?;
        publish_pair(
            shared_lock,
            local_lock,
            shared_changed,
            local_changed,
            || Ok(()),
        )
    }
}
