//! Publish gitlinks and absorbed module repositories through held directory roots.

use std::{collections::BTreeSet, num::NonZeroU32, path::Path};

use crate::{
    Error, ObjectId, ObjectKind, Repository,
    fsx::{Anchor, Kind},
    inspection::{StoredEntry, store_corrupt},
    reftable::{Change, RefValue},
    store::{self, config::Config},
    submodule::{
        GITLINK, GitModules, MODULE_LIMIT, ModuleUpdate, active_value, bytes_path,
        lexical_absolute, module_paths, native_bytes, open_child, validate_url,
    },
    transport::{self, quarantine::PrivateDir},
};

use super::{
    CommitRequest, HistoryOutcome, LocalRepository, LockFile, MergePolicy, SwitchTarget,
    branch::{HEAD, Head, WorkflowError, boxed, is_parent, join, read},
    config::{self, Edit, append, assignment, header},
    failpoint,
    index::{MetadataSnapshot, encode_index},
    index_plumbing::snapshot,
    switch::{Checkout, Leaf, Tree, entry, tree_index, validate_names},
};

const GITMODULES: &[u8] = b".gitmodules";

#[derive(Default)]
pub struct SubmoduleAdd<'a> {
    pub name: Option<&'a [u8]>,
    pub branch: Option<&'a [u8]>,
    pub force: bool,
    /// Create a shallow module history with this many commits.
    pub depth: Option<NonZeroU32>,
    pub reference: Option<&'a Path>,
    pub dissociate: bool,
}

#[derive(Clone, Copy, Default)]
pub struct SubmoduleUpdate<'a> {
    pub init: bool,
    pub recursive: bool,
    pub remote: bool,
    pub no_fetch: bool,
    pub force: bool,
    /// Overrides `submodule.<name>.update` for every selected module.
    pub mode: Option<ModuleUpdate>,
    /// Fetch or clone a shallow history with this many commits.
    pub depth: Option<NonZeroU32>,
    pub reference: Option<&'a Path>,
    pub dissociate: bool,
    /// Author and committer for merge and rebase inside a module.
    pub request: Option<&'a CommitRequest>,
}

/// One module that `submodule update` changed, with its superproject path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubmoduleUpdated {
    pub path: Vec<u8>,
    pub id: ObjectId,
    pub action: ModuleUpdate,
}

/// A module that `submodule init` registered for the first time.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubmoduleRegistered {
    pub name: Vec<u8>,
    pub path: Vec<u8>,
    pub url: Vec<u8>,
}

/// A checked-out module of this repository.
pub struct PopulatedModule {
    pub name: Vec<u8>,
    /// Path relative to the immediate superproject.
    pub path: Vec<u8>,
    /// The gitlink commit recorded in the superproject index.
    pub id: ObjectId,
    pub worktree: std::path::PathBuf,
    pub repo: Repository,
}

struct Module {
    name: Vec<u8>,
    path: Vec<u8>,
    url: Vec<u8>,
    active: Option<Vec<u8>>,
    branch: Option<Vec<u8>>,
    update: Option<ModuleUpdate>,
    id: ObjectId,
}

struct Roots<'a> {
    wt: &'a Anchor,
    git: &'a Anchor,
    common: &'a Anchor,
}

impl Repository {
    pub fn branch_with_submodules(&self, name: &[u8], start: &[u8]) -> Result<(), Error> {
        if !self
            .config_bool("submodule.propagateBranches")?
            .unwrap_or(false)
        {
            return Err(Error::UnsupportedCapability(
                "branch recursion requires submodule.propagateBranches",
            ));
        }
        let mut plans = Vec::new();
        self.plan_branches(name, start, 0, &mut plans)?;
        for (local, id) in plans {
            local.create_branch_ergonomic(name, id.to_string().as_bytes())?;
        }
        Ok(())
    }

    fn plan_branches(
        &self,
        name: &[u8],
        start: &[u8],
        depth: usize,
        plans: &mut Vec<(LocalRepository, ObjectId)>,
    ) -> Result<(), Error> {
        check_depth(depth)?;
        let local = anchored_local(self)?;
        local.preflight()?;
        let id = ObjectId::from(local.resolve_commit(start)?);
        local.preflight_new_branch(&super::branch::branch_name(name)?)?;
        let target = tree(self, id)?;
        for module in self.submodule_populated()? {
            if let Some(pin) = target.get(&module.path).filter(|pin| pin.mode == GITLINK) {
                module.repo.plan_branches(
                    name,
                    ObjectId::from(pin.oid).to_string().as_bytes(),
                    depth + 1,
                    plans,
                )?;
            }
        }
        plans.push((local, id));
        Ok(())
    }

    fn module_roots(&self) -> Result<Roots<'_>, Error> {
        self.inspection_execution_policy()?;
        if self.inner.worktree_config().is_some() {
            return Err(Error::UnsupportedCapability(
                "worktree-specific submodule configuration",
            ));
        }
        Ok(Roots {
            wt: self
                .inner
                .worktree_anchor()
                .ok_or(Error::UnsupportedCapability("worktree required"))?,
            git: self.inner.git_anchor(),
            common: self.inner.shared(),
        })
    }

    /// Roots for operations that check out a module. Git keeps a linked
    /// worktree's module repositories below `worktrees/<id>/modules`; rgit
    /// does not, and reusing the main worktree's `modules/<name>` would
    /// repoint its `core.worktree` at this checkout. Refused before the first
    /// write (PWR-504).
    fn checkout_roots(&self) -> Result<Roots<'_>, Error> {
        let roots = self.module_roots()?;
        if roots.git.id()? != roots.common.id()? {
            return Err(Error::UnsupportedCapability(
                "submodule checkout in a linked worktree",
            ));
        }
        Ok(roots)
    }

    fn selected_modules(&self, roots: &Roots<'_>, paths: &[Vec<u8>]) -> Result<Vec<Module>, Error> {
        for path in paths {
            if path != b"." {
                validate_module_path(path)?;
            }
        }
        let (_, index) = snapshot(self, roots.git)?;
        let raw = self
            .gitmodules_bytes(crate::submodule::GitModulesSource::Worktree)?
            .unwrap_or_default();
        let config = Config::parse(raw.clone())?;
        let declared = GitModules::parse(&raw)?;
        let mapping = module_paths(raw)?;
        let mut matched = vec![false; paths.len()];
        let mut selected = Vec::new();
        for row in index.entries.into_iter().filter(|row| row.mode == GITLINK) {
            let mut include = paths.is_empty();
            for (path, matched) in paths.iter().zip(&mut matched) {
                if path == b"." || *path == row.path || is_parent(path, &row.path) {
                    *matched = true;
                    include = true;
                }
            }
            if !include {
                continue;
            }
            if row.stage != 0 {
                return Err(Error::UnmergedIndex);
            }
            validate_module_path(&row.path)?;
            let name = mapping
                .get(&row.path)
                .ok_or_else(|| store_corrupt("Missing .gitmodules path"))?;
            validate_module_path(name)?;
            validate_directories(roots.wt, &row.path)?;
            validate_directories(roots.common, &join(b"modules", name))?;
            let get = |key| config.get(b"submodule", Some(name), key);
            let url = get(b"url")
                .and_then(|entry| entry.value.as_deref())
                .ok_or_else(|| store_corrupt("Missing .gitmodules URL"))?;
            // Registration marks a module active unless a `submodule.active`
            // pattern already selects it, as Git's init does.
            let active = match self.submodule_active_pattern(&row.path)? {
                Some(true) => None,
                _ => Some(b"true".to_vec()),
            };
            let branch = get(b"branch").and_then(|entry| entry.value.clone());
            let update = declared.by_name(name).and_then(|module| module.update);
            selected.push(Module {
                name: name.clone(),
                path: row.path,
                id: row.id,
                url: resolve_url(self, url, true, None)?,
                active,
                branch,
                update,
            });
        }
        if let Some((path, _)) = paths.iter().zip(matched).find(|(_, matched)| !*matched) {
            return Err(Error::InvalidPath(path.clone()));
        }
        Ok(selected)
    }

    pub fn submodule_init(&self, paths: &[Vec<u8>]) -> Result<Vec<SubmoduleRegistered>, Error> {
        let _fsync = self.enter_fsync_policy()?;
        let roots = self.module_roots()?;
        let mut modules = self.selected_modules(&roots, paths)?;
        self.filter_init(paths, &mut modules)?;
        let fresh = unregistered(self, &modules);
        register(roots.common, &modules, false)?;
        Ok(fresh)
    }

    fn filter_init(&self, paths: &[Vec<u8>], modules: &mut Vec<Module>) -> Result<(), Error> {
        if paths.is_empty()
            && self
                .inner
                .config()
                .get(b"submodule", None, b"active")
                .is_some()
        {
            let mut active = Vec::new();
            for module in modules.drain(..) {
                if self.submodule_active(&module.name, &module.path)? {
                    active.push(module);
                }
            }
            *modules = active;
        }
        Ok(())
    }

    pub fn submodule_sync(
        &self,
        paths: &[Vec<u8>],
        recursive: bool,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let mut synced = Vec::new();
        self.sync_modules(paths, recursive, 0, b"", &mut synced)?;
        Ok(synced)
    }

    fn sync_modules(
        &self,
        paths: &[Vec<u8>],
        recursive: bool,
        depth: usize,
        prefix: &[u8],
        synced: &mut Vec<Vec<u8>>,
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        check_depth(depth)?;
        let roots = self.module_roots()?;
        let modules = self.selected_modules(&roots, paths)?;
        let mut children = Vec::new();
        for module in &modules {
            if self.submodule_active(&module.name, &module.path)? {
                children.push((module, absorbed_child(&roots, module)?));
            }
        }
        config::edit_at(
            roots.common,
            |config| {
                let mut edits = Vec::new();
                for (module, _) in &children {
                    setting(
                        config,
                        &mut edits,
                        b"submodule",
                        &module.name,
                        b"url",
                        &module.url,
                    )?;
                }
                Ok((edits, ()))
            },
            |()| Ok(()),
        )?;
        for (module, child) in children {
            let path = [prefix, &module.path].concat();
            synced.push(path.clone());
            if let Some(child) = child {
                let _child_fsync = child.enter_fsync_policy()?;
                edit_settings(
                    child.inner.shared(),
                    b"remote",
                    child.default_module_remote()?,
                    &[(b"url", &module.url)],
                )?;
                if recursive {
                    let child =
                        absorbed_child(&roots, module)?.ok_or_else(|| changed(&module.path))?;
                    child.sync_modules(
                        &[],
                        true,
                        depth + 1,
                        &[path.as_slice(), b"/"].concat(),
                        synced,
                    )?;
                }
            }
        }
        Ok(())
    }

    pub fn submodule_set_url(&self, path: &[u8], url: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let _fsync = self.enter_fsync_policy()?;
        resolve_url(self, url, true, None)?;
        let paths = [path.to_vec()];
        let roots = self.module_roots()?;
        let modules = self.selected_modules(&roots, &paths)?;
        let module = modules
            .first()
            .filter(|m| m.path == path)
            .ok_or_else(|| changed(path))?;
        if self.submodule_active(&module.name, path)? {
            absorbed_child(&roots, module)?;
        }
        self.edit_module(path, b"url", Some(url))?;
        self.submodule_sync(&paths, false)
    }

    pub fn submodule_set_branch(&self, path: &[u8], branch: Option<&[u8]>) -> Result<bool, Error> {
        let _fsync = self.enter_fsync_policy()?;
        if let Some(branch) = branch {
            crate::submodule::validate_branch(branch)?;
        }
        self.edit_module(path, b"branch", branch)
    }

    // Change one assignment in place. Retain comments, unrelated keys and
    // unstaged edits. Never recreate an absent sparse worktree file.
    fn edit_module(&self, path: &[u8], key: &[u8], value: Option<&[u8]>) -> Result<bool, Error> {
        let roots = self.module_roots()?;
        validate_module_path(path)?;
        config::edit_named(
            roots.wt,
            GITMODULES,
            |config| {
                let modules = GitModules::parse(config.raw())?;
                let module = modules
                    .by_path(path)
                    .ok_or_else(|| Error::InvalidPath(path.to_vec()))?;
                let mut replacement = Vec::new();
                if let Some(value) = value {
                    replacement.extend_from_slice(key);
                    replacement.extend_from_slice(b" = ");
                    crate::submodule::write_value(&mut replacement, value);
                }
                let mut edits = Vec::new();
                let mut last = None;
                for (entry, range) in config.entries().iter().zip(&config.variables) {
                    if entry.section.as_ref() == b"submodule"
                        && entry.subsection.as_deref() == Some(&module.name)
                    {
                        last = Some(range.end);
                        if entry.name == key {
                            let mut range = range.clone();
                            if value.is_none() {
                                let start = config.raw()[..range.start]
                                    .iter()
                                    .rposition(|&c| c == b'\n')
                                    .map_or(0, |i| i + 1);
                                let line_end = match config.raw().get(range.end..) {
                                    Some([b'\r', b'\n', ..]) => Some(range.end + 2),
                                    Some([b'\n', ..]) => Some(range.end + 1),
                                    Some([]) => Some(range.end),
                                    _ => None,
                                };
                                if config.raw()[start..range.start].trim_ascii().is_empty()
                                    && let Some(end) = line_end
                                {
                                    range = start..end;
                                }
                            }
                            edits.push((range, replacement.clone()));
                        }
                    }
                }
                if edits.len() > 1 {
                    return Err(changed(GITMODULES));
                }
                if edits.is_empty() && value.is_some() {
                    let end = last.ok_or_else(|| changed(GITMODULES))?;
                    let at = config.raw()[end..]
                        .iter()
                        .position(|&c| c == b'\n')
                        .map_or(config.raw().len(), |i| end + i);
                    edits.push((at..at, [b"\n\t".as_slice(), &replacement].concat()));
                }
                Ok((edits, ()))
            },
            |()| Ok(()),
        )
    }

    pub fn submodule_add(
        &self,
        remote: &[u8],
        path: &[u8],
        options: SubmoduleAdd<'_>,
        transport: &transport::Options,
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        let roots = self.checkout_roots()?;
        let name = options.name.unwrap_or(path);
        validate_module_path(path)?;
        if path
            .split(|&byte| byte == b'/')
            .next()
            .is_some_and(|part| part.eq_ignore_ascii_case(GITMODULES))
        {
            return Err(Error::InvalidPath(path.to_vec()));
        }
        validate_module_path(name)?;
        validate_directories(roots.wt, path)?;
        validate_directories(roots.common, &join(b"modules", name))?;
        let url = resolve_url(self, remote, true, Some(transport))?;
        if let Some(branch) = options.branch {
            validate_branch(branch)?;
        }
        let (snapshot, mut state) = snapshot(self, roots.git)?;
        let before = read(roots.wt, GITMODULES, MODULE_LIMIT)?;
        let mut modules = before.clone().unwrap_or_default();
        let mapping = module_paths(modules.clone())?;
        if mapping.iter().any(|(p, n)| {
            (p.as_slice() != path || n.as_slice() != name)
                && (paths_overlap(p, path) || paths_overlap(n, name))
        }) {
            return Err(changed(path));
        }
        let prior = mapping.get(path).is_some_and(|n| n == name);
        if prior {
            let config = Config::parse(modules.clone())?;
            if config
                .get(b"submodule", Some(name), b"url")
                .and_then(|e| e.value.as_deref())
                != Some(remote)
                || config
                    .get(b"submodule", Some(name), b"branch")
                    .and_then(|e| e.value.as_deref())
                    != options.branch
            {
                return Err(changed(GITMODULES));
            }
        } else {
            if !modules.is_empty() && !modules.ends_with(b"\n") {
                modules.push(b'\n');
            }
            // Git writes `.gitmodules` values unquoted unless they need it.
            modules.extend(
                GitModules {
                    modules: vec![crate::submodule::ModuleEntry {
                        name: name.to_vec(),
                        path: Some(path.to_vec()),
                        url: Some(remote.to_vec()),
                        branch: options.branch.map(<[u8]>::to_vec),
                        ..Default::default()
                    }],
                }
                .serialize()?,
            );
        }
        if modules.len() > MODULE_LIMIT {
            return Err(WorkflowError::Limit(".gitmodules").into());
        }
        for row in state
            .entries
            .iter()
            .filter(|row| paths_overlap(path, &row.path) || row.path == GITMODULES)
        {
            if row.stage != 0
                || row.assume_valid
                || row.skip_worktree
                || row.intent_to_add
                || (row.path != GITMODULES && (row.path != path || row.mode != GITLINK || !prior))
            {
                return Err(changed(&row.path));
            }
        }
        let (exclude, attributes) = super::index::read_info_metadata(roots.common)?;
        let mut metadata =
            MetadataSnapshot::new(self.inner.settings().ignore_case, exclude, attributes);
        metadata.read_directory(roots.wt, b"")?;
        for ancestor in super::branch::parents(path) {
            if roots.wt.lstat(&join(ancestor, b".git"))?.is_some() {
                return Err(Error::InvalidPath(path.to_vec()));
            }
            metadata.read_directory(roots.wt, ancestor)?;
        }
        if !options.force && metadata.is_ignored(path, true)? {
            return Err(Error::UnsupportedCapability(
                "ignored submodule path requires --force",
            ));
        }
        metadata.check(GITMODULES, false)?;
        let module = Module {
            name: name.to_vec(),
            path: path.to_vec(),
            url,
            active: Some(b"true".to_vec()),
            branch: options.branch.map(<[u8]>::to_vec),
            update: None,
            id: ObjectId::null(self.object_hash()),
        };

        let local = anchored_local(self)?;
        local.preflight()?;
        super::object::check_object_store(roots.common)?;
        validate_names(
            &local,
            state
                .entries
                .iter()
                .filter(|row| row.path != path && row.path != GITMODULES)
                .map(|row| row.path.as_slice())
                .chain([path, GITMODULES]),
        )?;
        config::edit_at(
            roots.common,
            |config| {
                let mut edits = register_edits(config, std::slice::from_ref(&module), true)?;
                if edits.is_empty() {
                    edits.push(append(config, Vec::new()));
                }
                Ok((edits, ()))
            },
            |()| {
                let mut index_lock =
                    LockFile::acquire_at(roots.git, b"index", crate::fsx::FsyncComponent::Index)?;
                let mut modules_lock = LockFile::acquire_at(
                    roots.wt,
                    GITMODULES,
                    crate::fsx::FsyncComponent::Worktree,
                )?;
                snapshot.confirm(roots.git)?;
                if read(roots.wt, GITMODULES, MODULE_LIMIT)? != before {
                    return Err(changed(GITMODULES));
                }
                let existing = absorbed_child(&roots, &module)?;
                let id = match existing {
                    Some(repo) => {
                        if !same_module_origin(&repo, &module.url, roots.wt.display_path())? {
                            return Err(changed(path));
                        }
                        repo.inner.head_id()?.ok_or_else(|| changed(path))?.into()
                    }
                    None => materialize(
                        self,
                        &roots,
                        &module,
                        None,
                        false,
                        SubmoduleUpdate {
                            depth: options.depth,
                            reference: options.reference,
                            dissociate: options.dissociate,
                            ..Default::default()
                        },
                        transport,
                    )?,
                };
                state
                    .entries
                    .retain(|row| row.path != GITMODULES && row.path != path);
                let blob = self.write_loose_object_at(roots.common, ObjectKind::Blob, &modules)?;
                state.entries.push(StoredEntry::from(entry(
                    GITMODULES,
                    Leaf {
                        mode: 0o100644,
                        oid: blob.oid(),
                    },
                )));
                state.entries.push(StoredEntry::from(entry(
                    path,
                    Leaf {
                        mode: GITLINK,
                        oid: id.oid(),
                    },
                )));
                state.entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));

                index_lock.write_all(&encode_index(&state)?)?;
                index_lock.sync_content()?;
                modules_lock.write_all(&modules)?;
                modules_lock.sync_content()?;
                failpoint("submodule.add-before-publication")?;
                snapshot.confirm(roots.git)?;
                index_lock.confirm_ownership()?;
                modules_lock.confirm_ownership()?;
                if read(roots.wt, GITMODULES, MODULE_LIMIT)? != before {
                    return Err(changed(GITMODULES));
                }
                modules_lock.publish_synced()?;
                failpoint("submodule.add-before-index")?;
                index_lock.publish_synced()
            },
        )?;
        Ok(())
    }

    pub fn submodule_update(
        &self,
        paths: &[Vec<u8>],
        options: SubmoduleUpdate<'_>,
        transport: &transport::Options,
    ) -> Result<Vec<SubmoduleUpdated>, Error> {
        let mut updated = Vec::new();
        self.update_modules(paths, options, transport, b"", 0, &mut updated)?;
        Ok(updated)
    }

    fn update_modules(
        &self,
        paths: &[Vec<u8>],
        options: SubmoduleUpdate<'_>,
        transport: &transport::Options,
        prefix: &[u8],
        depth: usize,
        updated: &mut Vec<SubmoduleUpdated>,
    ) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        check_depth(depth)?;
        let roots = self.checkout_roots()?;
        let mut modules = self.selected_modules(&roots, paths)?;
        if options.init {
            self.filter_init(paths, &mut modules)?;
            register(roots.common, &modules, false)?;
        }
        let config =
            Config::parse(read(roots.common, b"config", MODULE_LIMIT)?.unwrap_or_default())?;
        for module in &mut modules {
            let configured_url = config
                .get(b"submodule", Some(&module.name), b"url")
                .and_then(|e| e.value.as_deref());
            let active = match config.get(b"submodule", Some(&module.name), b"active") {
                Some(entry) => active_value(entry.value.as_deref())?,
                None => match self.submodule_active_pattern(&module.path)? {
                    Some(selected) => selected,
                    None => configured_url.is_some(),
                },
            };
            if !active {
                continue;
            }
            let configured = config
                .get(b"submodule", Some(&module.name), b"update")
                .map(|entry| ModuleUpdate::parse(entry.value.as_deref().unwrap_or_default()))
                .transpose()?;
            let strategy = options
                .mode
                .or(configured)
                .or(module.update)
                .unwrap_or_default();
            if strategy == ModuleUpdate::None {
                continue;
            }
            if let Some(url) = configured_url {
                module.url = resolve_url(self, url, false, None)?;
            }
            if options.remote {
                module.branch = update_branch(self, &config, module)?;
            }
            let target = (!options.remote).then_some(module.id);
            let display = [prefix, module.path.as_slice()].concat();
            if let Some(child) = absorbed_child(&roots, module)? {
                let id = fetch_target(&child, module, target, options, transport)?;
                let current = child.inner.head_id()?.map(ObjectId::from);
                if current != Some(id) || options.force {
                    failpoint("submodule.update-before-integrate")?;
                    match strategy {
                        ModuleUpdate::Checkout | ModuleUpdate::None => {
                            project(&child, id, true, options.force, false)?;
                        }
                        ModuleUpdate::Merge | ModuleUpdate::Rebase => {
                            integrate(&child, id, strategy, options.request, &display)?;
                        }
                    }
                    updated.push(SubmoduleUpdated {
                        path: display.clone(),
                        id,
                        action: if strategy == ModuleUpdate::None {
                            ModuleUpdate::Checkout
                        } else {
                            strategy
                        },
                    });
                }
            } else {
                // A fresh clone is always checked out, whatever the strategy.
                let id = materialize(self, &roots, module, target, true, options, transport)?;
                updated.push(SubmoduleUpdated {
                    path: display.clone(),
                    id,
                    action: ModuleUpdate::Checkout,
                });
            }
            if options.recursive {
                let child = absorbed_child(&roots, module)?.ok_or_else(|| changed(&module.path))?;
                let nested = [display.as_slice(), b"/"].concat();
                child.update_modules(&[], options, transport, &nested, depth + 1, updated)?;
            }
        }
        Ok(())
    }

    /// Finish `clone --recurse-submodules`: select every module with
    /// `submodule.active = .`, then initialize and update them recursively.
    pub fn submodule_clone_recursive(
        &self,
        options: SubmoduleUpdate<'_>,
        transport: &transport::Options,
    ) -> Result<Vec<SubmoduleUpdated>, Error> {
        let roots = self.module_roots()?;
        config::edit_at(
            roots.common,
            |config| {
                let present = config.entries().iter().any(|entry| {
                    entry.section.as_ref() == b"submodule"
                        && entry.subsection.is_none()
                        && entry.name == b"active"
                });
                let edits = if present {
                    Vec::new()
                } else {
                    vec![append(config, b"[submodule]\n\tactive = .\n".to_vec())]
                };
                Ok((edits, ()))
            },
            |()| Ok(()),
        )?;
        // Reload so the new pattern is visible to registration.
        let repo = Repository {
            inner: store::Repository::open_submodule(roots.git.clone(), roots.wt.clone())?,
        };
        repo.submodule_update(
            &[],
            SubmoduleUpdate {
                init: true,
                recursive: true,
                ..options
            },
            transport,
        )
    }

    /// Populated active modules for recursive repository operations.
    /// Each entry holds the opened module so a caller can recurse into it
    /// after running its command there.
    pub fn submodule_populated(&self) -> Result<Vec<PopulatedModule>, Error> {
        self.populated_modules(true)
    }

    /// Foreach visits every populated checkout even if recursion is disabled.
    pub fn submodule_foreach(&self) -> Result<Vec<PopulatedModule>, Error> {
        self.populated_modules(false)
    }

    fn populated_modules(&self, active_only: bool) -> Result<Vec<PopulatedModule>, Error> {
        let roots = self.module_roots()?;
        let (_, index) = snapshot(self, roots.git)?;
        if !index.entries.iter().any(|row| row.mode == GITLINK) {
            return Ok(Vec::new());
        }
        let modules = self.gitmodules(crate::submodule::GitModulesSource::Worktree)?;
        let mut result = Vec::new();
        for row in index
            .entries
            .into_iter()
            .filter(|row| row.mode == GITLINK && row.stage == 0)
        {
            let Some(module) = modules.by_path(&row.path) else {
                continue;
            };
            if active_only && !self.submodule_active(&module.name, &row.path)? {
                continue;
            }
            let Some(repo) = open_child(roots.wt, roots.common, &row.path)? else {
                continue;
            };
            let Some(worktree) = repo.work_dir().map(Path::to_path_buf) else {
                continue;
            };
            result.push(PopulatedModule {
                name: module.name.clone(),
                path: row.path,
                id: row.id,
                worktree,
                repo,
            });
        }
        Ok(result)
    }

    /// Move embedded repositories under the superproject without copying
    /// objects or overwriting an existing module directory.
    pub fn submodule_absorb_gitdirs(&self, paths: &[Vec<u8>]) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        let roots = self.checkout_roots()?;
        let modules = self.selected_modules(&roots, paths)?;
        let mut moves = Vec::new();
        for module in modules {
            let Some(child) = open_child(roots.wt, roots.common, &module.path)? else {
                continue;
            };
            let wt = roots.wt.sub(&module.path)?;
            let git = child.inner.git_anchor();
            if wt
                .lstat(b".git")?
                .is_some_and(|m| matches!(m.kind, Kind::File { .. }))
            {
                absorbed_child(&roots, &module)?;
                continue;
            }
            child.checkout_roots()?;
            let destination = join(b"modules", &module.name);
            if roots.common.lstat(&destination)?.is_some()
                || git.lstat(b"worktrees")?.is_some()
                || git.lstat(b"modules")?.is_some()
                || git.lstat(b"objects/info/alternates")?.is_some()
                || child
                    .inner
                    .config()
                    .get(b"core", None, b"worktree")
                    .is_some()
                || child.object_hash() != self.object_hash()
            {
                return Err(Error::UnsupportedCapability(
                    "non-standalone embedded git directory or occupied destination",
                ));
            }
            let final_git = roots.common.display_path().join(bytes_path(&destination)?);
            let setting = git_relative(&final_git, wt.display_path())?;
            let pointer = git_relative(wt.display_path(), &final_git)?;
            // Keep only the identity. Windows cannot rename the directory
            // while the repository or a lock inside it holds open handles.
            moves.push((module, wt, git.id()?, destination, setting, pointer));
        }
        for (module, wt, id, destination, setting, pointer) in moves {
            let (parent, leaf) = ensure_parent(roots.common, &destination)?;
            let mut marker =
                LockFile::acquire_at(&wt, b".git", crate::fsx::FsyncComponent::Worktree)?;
            marker.write_all(&[b"gitdir: ".as_slice(), &pointer, b"\n"].concat())?;
            marker.sync_content()?;
            let snapshot = read(&wt, b".git/config", MODULE_LIMIT)?.unwrap_or_default();
            failpoint("submodule.absorb-before-move")?;
            marker.confirm_ownership()?;
            if roots.wt.sub(&module.path)?.id()? != wt.id()? || wt.sub(b".git")?.id()? != id {
                return Err(changed(&module.path));
            }
            if wt.lstat(b".git/config.lock")?.is_some() {
                return Err(Error::Locked(wt.display_path().join(".git/config.lock")));
            }
            wt.rename_to(b".git", &parent, &leaf)?;
            // Acquire config.lock only at the new location. Check the
            // pre-move bytes as well as edit_at's under-lock preimage.
            let result = (|| {
                let git = parent.sub(&leaf)?;
                if git.id()? != id {
                    return Err(changed(&module.path));
                }
                parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
                wt.sync_component(crate::fsx::FsyncComponent::Worktree)?;
                failpoint("submodule.absorb-after-move")?;
                config::edit_at(
                    &git,
                    |config| {
                        if config.raw() != snapshot
                            || config.get(b"core", None, b"worktree").is_some()
                        {
                            return Err(changed(&module.path));
                        }
                        Ok((
                            vec![append(
                                config,
                                [
                                    b"[core]\n\t".as_slice(),
                                    &assignment(b"worktree", &setting)?,
                                    b"\n",
                                ]
                                .concat(),
                            )],
                            (),
                        ))
                    },
                    |()| {
                        marker.confirm_ownership()?;
                        if roots.common.sub(&destination)?.id()? != id
                            || roots.wt.sub(&module.path)?.id()? != wt.id()?
                        {
                            return Err(changed(&module.path));
                        }
                        Ok(())
                    },
                )
            })();
            if let Err(error) = result {
                // Drop the reopened gitdir and lock before the reverse rename.
                // Never clobber a successor marker or roll back a published config.
                if !super::lock::after_publication(&error)
                    && parent.lstat(&leaf)?.is_some_and(|meta| meta.id == id)
                {
                    parent.rename_to(&leaf, &wt, b".git")?;
                    wt.sync_component(crate::fsx::FsyncComponent::Worktree)?;
                    parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
                }
                return Err(error);
            }
            if roots.common.sub(&destination)?.id()? != id
                || roots.wt.sub(&module.path)?.id()? != wt.id()?
            {
                return Err(changed(&module.path));
            }
            marker.commit_new()?;
            failpoint("submodule.absorb-published")?;
        }
        Ok(())
    }

    pub fn submodule_deinit(&self, paths: &[Vec<u8>], all: bool, force: bool) -> Result<(), Error> {
        let _fsync = self.enter_fsync_policy()?;
        if paths.is_empty() != all {
            return Err(Error::UnsupportedCapability(
                "submodule deinit requires --all or paths",
            ));
        }
        let roots = self.module_roots()?;
        let modules = self.selected_modules(&roots, paths)?;
        let mut children = Vec::new();
        for module in &modules {
            if let Some(child) = absorbed_child(&roots, module)? {
                if !force {
                    require_clean(&child, 0)?;
                }
                children.push((module, child));
            }
        }
        let has_children = !children.is_empty();
        config::edit_at(
            roots.common,
            |config| {
                let mut edits = Vec::new();
                for (i, ((section, name), range)) in config.headers.iter().enumerate() {
                    if section.as_ref() == b"submodule"
                        && modules
                            .iter()
                            .any(|module| name.as_deref() == Some(module.name.as_slice()))
                    {
                        let end = config
                            .headers
                            .get(i + 1)
                            .map_or(config.raw().len(), |(_, next)| next.start);
                        edits.push((range.start..end, Vec::new()));
                    }
                }
                // The config lock serializes worktree removal even after an earlier
                // attempt removed the local configuration section.
                if edits.is_empty() && has_children {
                    edits.push(append(config, Vec::new()));
                }
                Ok((edits, ()))
            },
            |()| {
                for (module, child) in children {
                    if !force {
                        require_clean(&child, 0)?;
                    }
                    remove_checkout(&roots, module, child)?;
                }
                Ok(())
            },
        )?;
        Ok(())
    }
}

fn unregistered(repo: &Repository, modules: &[Module]) -> Vec<SubmoduleRegistered> {
    modules
        .iter()
        .filter(|module| {
            repo.inner
                .config()
                .get(b"submodule", Some(&module.name), b"url")
                .is_none()
        })
        .map(|module| SubmoduleRegistered {
            name: module.name.clone(),
            path: module.path.clone(),
            url: module.url.clone(),
        })
        .collect()
}

/// Merge or rebase the module's current HEAD with the recorded commit.
fn integrate(
    child: &Repository,
    id: ObjectId,
    strategy: ModuleUpdate,
    request: Option<&CommitRequest>,
    path: &[u8],
) -> Result<(), Error> {
    let request = request.ok_or(Error::UnsupportedCapability(
        "submodule merge or rebase requires an identity",
    ))?;
    let hex = id.to_string();
    let outcome = if strategy == ModuleUpdate::Merge {
        let mut request = request.clone();
        let mut message = format!("Merge commit '{hex}'").into_bytes();
        // Like Git's default, name the destination branch (or `HEAD` when
        // detached) unless it is main or master.
        match child
            .symbolic_reference(HEAD, false)?
            .and_then(|name| name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec))
        {
            Some(branch) if matches!(branch.as_slice(), b"main" | b"master") => {}
            Some(branch) => {
                message.extend_from_slice(b" into ");
                message.extend_from_slice(&branch);
            }
            None => message.extend_from_slice(b" into HEAD"),
        }
        message.push(b'\n');
        request.message = message;
        child.merge(hex.as_bytes(), MergePolicy::FastForward, &request)?
    } else {
        child.rebase(hex.as_bytes(), None, request)?
    };
    match outcome {
        HistoryOutcome::Complete | HistoryOutcome::UpToDate => Ok(()),
        HistoryOutcome::Conflicted(_) | HistoryOutcome::Paused | HistoryOutcome::StoppedEmpty => {
            Err(WorkflowError::Conflict(path.to_vec()).into())
        }
    }
}

/// Populate a freshly cloned worktree whose tree records gitlinks. The
/// general checkout refuses gitlinks; this projection creates their empty
/// directories and stages them. Returns false when the tree has none.
pub(crate) fn checkout_clone(repo: &Repository, id: ObjectId) -> Result<bool, Error> {
    if !tree(repo, id)?.values().any(|leaf| leaf.mode == GITLINK) {
        return Ok(false);
    }
    project(repo, id, false, true, true)?;
    Ok(true)
}

fn check_depth(depth: usize) -> Result<(), Error> {
    if depth > 64 {
        return Err(WorkflowError::Limit("recursive submodules").into());
    }
    Ok(())
}

fn anchored_local(repo: &Repository) -> Result<LocalRepository, Error> {
    let worktree = repo
        .inner
        .worktree_anchor()
        .ok_or(Error::UnsupportedCapability("worktree required"))?;
    let git = repo.inner.git_anchor();
    Ok(LocalRepository {
        store: store::Repository::open_submodule(git.clone(), worktree.clone())?,
        common: repo.inner.shared().clone(),
        git: git.clone(),
        wt: Some(worktree.clone()),
    })
}

fn validate_module_path(path: &[u8]) -> Result<(), Error> {
    rgit_kernel::path::validate_path(path)?;
    if path
        .split(|&b| b == b'/')
        .any(|part| part.starts_with(b"-") || part.iter().any(u8::is_ascii_control))
    {
        return Err(Error::InvalidPath(path.to_vec()));
    }
    Ok(())
}

fn validate_directories(root: &Anchor, path: &[u8]) -> Result<(), Error> {
    for part in super::branch::parents(path).chain(std::iter::once(path)) {
        match root.lstat(part)?.map(|meta| meta.kind) {
            None => break,
            Some(Kind::Dir) => {}
            Some(_) => return Err(Error::InvalidPath(part.to_vec())),
        }
    }
    Ok(())
}

fn validate_branch(branch: &[u8]) -> Result<(), Error> {
    if branch.starts_with(b"-") {
        return Err(Error::InvalidRefName(branch.to_vec()));
    }
    rgit_kernel::refname::validate_refname(&[b"refs/heads/", branch].concat()).map_err(Error::from)
}

fn changed(path: &[u8]) -> Error {
    WorkflowError::Conflict(path.to_vec()).into()
}

fn paths_overlap(a: &[u8], b: &[u8]) -> bool {
    a == b || is_parent(a, b) || is_parent(b, a)
}

fn origin(repo: &Repository) -> Option<&[u8]> {
    repo.inner
        .config()
        .get(b"remote", Some(b"origin"), b"url")?
        .value
        .as_deref()
}

// A standalone clone made from the superproject can retain the absolute
// spelling "<worktree>/../child". Registration resolves the same relative
// URL against the parent. Only collapse leading parents of the known root:
// a later "dir/.." could cross a symlink and name a different repository.
fn same_module_origin(repo: &Repository, expected: &[u8], worktree: &Path) -> Result<bool, Error> {
    let Some(stored) = origin(repo) else {
        return Ok(false);
    };
    if stored == expected {
        return Ok(true);
    }
    let path = bytes_path(stored)?;
    let Ok(relative) = path.strip_prefix(worktree) else {
        return Ok(false);
    };
    use std::path::Component;
    if !worktree.is_absolute()
        || relative
            .components()
            .skip_while(|part| matches!(part, Component::ParentDir))
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Ok(false);
    }
    Ok(lexical_absolute(path)? == bytes_path(expected)?)
}

fn resolve_url(
    repo: &Repository,
    raw: &[u8],
    relative_to_origin: bool,
    add: Option<&transport::Options>,
) -> Result<Vec<u8>, Error> {
    validate_url(raw)?;
    let wt = repo
        .work_dir()
        .ok_or(Error::UnsupportedCapability("worktree required"))?;
    let local = transport::submodule_remote_path(raw).map_err(boxed)?;
    let url = if let Some(path) = local.filter(|path| path.is_relative()) {
        let base = if relative_to_origin && (raw.starts_with(b"./") || raw.starts_with(b"../")) {
            repo.inner
                .head_reference()?
                .0
                .and_then(|refname| refname.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec))
                .and_then(|branch| repo.inner.config().get(b"branch", Some(&branch), b"remote"))
                .and_then(|entry| entry.value.as_deref())
                .filter(|remote| *remote != b".")
                .and_then(|remote| repo.inner.config().get(b"remote", Some(remote), b"url"))
                .and_then(|entry| entry.value.as_deref())
                .or_else(|| origin(repo))
        } else {
            None
        };
        match base {
            Some(base) => relative_url(wt, base, &path)?,
            None => url_path(&lexical_absolute(&wt.join(path))?)?,
        }
    } else {
        raw.to_vec()
    };
    validate_url(&url)?;
    transport::approve_submodule_remote(repo, &url, add).map_err(boxed)?;
    Ok(url)
}

/// A resolved local URL as Git records it: `/` separators on every platform,
/// so Windows records `C:/dir/repo` rather than `C:\dir\repo`.
fn url_path(path: &Path) -> Result<Vec<u8>, Error> {
    let mut bytes = native_bytes(path.as_os_str())?.to_vec();
    if cfg!(windows) {
        for byte in &mut bytes {
            if *byte == b'\\' {
                *byte = b'/';
            }
        }
    }
    Ok(bytes)
}

fn relative_url(wt: &Path, base: &[u8], path: &Path) -> Result<Vec<u8>, Error> {
    validate_url(base)?;
    // Only a base without a scheme can name a local path; `scheme://host`
    // without a path is resolved below rather than refused as a remote.
    let scheme = base.windows(3).any(|bytes| bytes == b"://");
    if !scheme && let Some(base) = transport::submodule_remote_path(base).map_err(boxed)? {
        return url_path(&lexical_absolute(&wt.join(base).join(path))?);
    }
    // `scheme://host[/path]` keeps everything before the path; an scp-like
    // `[user@]host:path` keeps `host:` (and a leading `/` of an absolute
    // path). A URL without a path resolves against an empty path, as in Git
    // (PWR-504).
    let (prefix, remote, joiner) =
        if let Some(scheme) = base.windows(3).position(|bytes| bytes == b"://") {
            let host = scheme + 3;
            let slash = base[host..]
                .iter()
                .position(|&b| b == b'/')
                .map_or(base.len(), |slash| host + slash);
            (&base[..slash], &base[slash..], &b"/"[..])
        } else if let Some(colon) = base
            .iter()
            .position(|&b| b == b':')
            .filter(|&colon| colon != 0 && !base[..colon].contains(&b'/'))
        {
            let path = colon + 1;
            let rooted = base.get(path) == Some(&b'/');
            (&base[..path + usize::from(rooted)], &base[path..], &b""[..])
        } else {
            return Err(Error::UnsupportedCapability(
                "submodule relative URL without a remote path",
            ));
        };
    let parts = remote
        .split(|&byte| byte == b'/')
        .chain(native_bytes(path.as_os_str())?.split(|&byte| byte == b'/'));
    let mut resolved = Vec::new();
    for part in parts {
        match part {
            b"" | b"." => {}
            b".." if resolved.pop().is_none() => {
                return Err(Error::UnsupportedCapability(
                    "submodule relative URL escapes the remote root",
                ));
            }
            b".." => {}
            part => resolved.push(part),
        }
    }
    Ok([prefix, joiner, &resolved.join(&b'/')].concat())
}

fn update_branch(
    repo: &Repository,
    config: &Config,
    module: &Module,
) -> Result<Option<Vec<u8>>, Error> {
    let value = config
        .get(b"submodule", Some(&module.name), b"branch")
        .and_then(|entry| entry.value.clone())
        .or_else(|| module.branch.clone());
    let branch = if value.as_deref() == Some(b".") {
        Some(
            repo.symbolic_reference(HEAD, false)?
                .and_then(|name| name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec))
                .ok_or(Error::UnsupportedCapability(
                    "submodule inherits a detached superproject branch",
                ))?,
        )
    } else {
        value
    };
    if let Some(branch) = &branch {
        validate_branch(branch)?;
    }
    Ok(branch)
}

fn config_section(section: &[u8], name: &[u8], keys: &[(&[u8], &[u8])]) -> Result<Vec<u8>, Error> {
    let mut bytes = header(section, Some(name))?;
    bytes.push(b'\n');
    for (key, value) in keys {
        bytes.push(b'\t');
        bytes.extend(assignment(key, value)?);
        bytes.push(b'\n');
    }
    Ok(bytes)
}

fn setting(
    config: &Config,
    edits: &mut Vec<Edit>,
    section: &[u8],
    name: &[u8],
    key: &[u8],
    value: &[u8],
) -> Result<(), Error> {
    let mut entries = config
        .entries()
        .iter()
        .zip(&config.variables)
        .filter(|(e, _)| {
            e.section.as_ref() == section && e.subsection.as_deref() == Some(name) && e.name == key
        })
        .peekable();
    if entries.peek().is_none() {
        edits.push(append(
            config,
            config_section(section, name, &[(key, value)])?,
        ));
        return Ok(());
    }
    while let Some((entry, range)) = entries.next() {
        if entries.peek().is_some() {
            edits.push((range.clone(), Vec::new()));
        } else if entry.value.as_deref() != Some(value) {
            edits.push((range.clone(), assignment(key, value)?));
        }
    }
    Ok(())
}

fn edit_settings(
    root: &Anchor,
    section: &[u8],
    name: &[u8],
    fields: &[(&[u8], &[u8])],
) -> Result<(), Error> {
    config::edit_at(
        root,
        |config| {
            let mut edits = Vec::new();
            for (key, value) in fields {
                setting(config, &mut edits, section, name, key, value)?;
            }
            Ok((edits, ()))
        },
        |()| Ok(()),
    )?;
    Ok(())
}

fn register(root: &Anchor, modules: &[Module], overwrite: bool) -> Result<(), Error> {
    config::edit_at(
        root,
        |config| Ok((register_edits(config, modules, overwrite)?, ())),
        |()| Ok(()),
    )?;
    Ok(())
}

fn register_edits(
    config: &Config,
    modules: &[Module],
    overwrite: bool,
) -> Result<Vec<Edit>, Error> {
    let mut edits = Vec::new();
    for module in modules {
        if config.boolean(b"extensions", b"submodulepathconfig")? == Some(true) {
            setting(
                config,
                &mut edits,
                b"submodule",
                &module.name,
                b"gitdir",
                &join(b".git/modules", &module.name),
            )?;
        }
        // `add` (overwrite) records the URL first; `init` records activity first.
        let active = (b"active".as_slice(), module.active.as_deref());
        let url = (b"url".as_slice(), Some(module.url.as_slice()));
        let fields = if overwrite {
            [url, active]
        } else {
            [active, url]
        };
        for (key, value) in fields.into_iter().chain([(
            b"update".as_slice(),
            module.update.map(ModuleUpdate::as_bytes),
        )]) {
            if let Some(value) = value
                && (overwrite || config.get(b"submodule", Some(&module.name), key).is_none())
            {
                setting(config, &mut edits, b"submodule", &module.name, key, value)?;
            }
        }
    }
    Ok(edits)
}

fn absorbed_child(roots: &Roots<'_>, module: &Module) -> Result<Option<Repository>, Error> {
    let Some(child) = open_child(roots.wt, roots.common, &module.path)? else {
        return Ok(None);
    };
    let git = roots.common.sub(&join(b"modules", &module.name))?;
    if git.id()? != child.inner.git_anchor().id()? {
        return Err(Error::UnsupportedCapability(
            "submodule gitfile does not name its own module directory",
        ));
    }
    Ok(Some(child))
}

pub(super) fn ensure_gitlink(wt: &Anchor, path: &[u8]) -> Result<(), Error> {
    let (parent, name) = ensure_parent(wt, path)?;
    if parent.mkdir(&name)? {
        parent.sync_component(crate::fsx::FsyncComponent::Worktree)?;
    } else {
        parent.sub(&name)?;
    }
    Ok(())
}

fn ensure_parent(root: &Anchor, path: &[u8]) -> Result<(Anchor, Vec<u8>), Error> {
    let (parent, leaf) = path
        .iter()
        .rposition(|&byte| byte == b'/')
        .map_or((&b""[..], path), |split| {
            (&path[..split], &path[split + 1..])
        });
    let mut root = root.clone();
    if !parent.is_empty() {
        for part in parent.split(|&b| b == b'/') {
            if root.mkdir(part)? {
                root.sync_component(crate::fsx::FsyncComponent::Reference)?;
            }
            root = root.sub(part)?;
        }
    }
    Ok((root, leaf.to_vec()))
}

fn materialize(
    parent: &Repository,
    roots: &Roots<'_>,
    module: &Module,
    target: Option<ObjectId>,
    detach: bool,
    update: SubmoduleUpdate<'_>,
    options: &transport::Options,
) -> Result<ObjectId, Error> {
    let (wt_parent, wt_name) = ensure_parent(roots.wt, &module.path)?;
    let (git_parent, git_name) = ensure_parent(roots.common, &join(b"modules", &module.name))?;
    let _guard = LockFile::acquire_at(
        &git_parent,
        &git_name,
        crate::fsx::FsyncComponent::Reference,
    )?;
    let before = wt_parent.lstat(&wt_name)?;
    if before.is_some() && !wt_parent.read_dir(&wt_name)?.is_empty() {
        return Err(changed(&module.path));
    }
    let staged_wt = PrivateDir::new(&wt_parent, ".rgit-submodule-").map_err(boxed)?;
    let wt = staged_wt.anchor().map_err(boxed)?;
    let staged_git;
    let (repo, id) = if git_parent.lstat(&git_name)?.is_some() {
        staged_git = None;
        let git = git_parent.sub(&git_name)?;
        let repo = Repository {
            inner: store::Repository::open_submodule(git, wt.clone())?,
        };
        if repo.object_hash() != parent.object_hash()
            || !same_module_origin(&repo, &module.url, roots.wt.display_path())?
        {
            return Err(changed(&module.name));
        }
        let id = if !detach {
            repo.inner
                .head_id()?
                .ok_or_else(|| changed(&module.name))?
                .into()
        } else {
            fetch_target(&repo, module, target, update, options)?
        };
        (repo, id)
    } else {
        staged_git = Some(PrivateDir::new(&git_parent, ".rgit-module-").map_err(boxed)?);
        let git = staged_git
            .as_ref()
            .ok_or_else(|| changed(&module.name))?
            .anchor()
            .map_err(boxed)?;
        transport::clone_submodule(
            parent,
            git,
            wt.clone(),
            &module.url,
            transport::ModuleSelection {
                branch: if !detach || target.is_none() {
                    module.branch.as_deref()
                } else {
                    None
                },
                target,
                depth: update.depth,
                reference: update.reference,
                dissociate: update.dissociate,
            },
            options,
        )
        .map_err(boxed)?
    };
    let final_wt = wt_parent.display_path().join(bytes_path(&wt_name)?);
    let final_git = git_parent.display_path().join(bytes_path(&git_name)?);
    let wt_setting = git_relative(&final_git, &final_wt)?;
    config::edit_at(
        repo.inner.shared(),
        |config| {
            let mut edits = Vec::new();
            if let Some((_, range)) =
                config
                    .entries()
                    .iter()
                    .zip(&config.variables)
                    .rev()
                    .find(|(e, _)| {
                        e.section.as_ref() == b"core"
                            && e.subsection.is_none()
                            && e.name == b"worktree"
                    })
            {
                edits.push((range.clone(), assignment(b"worktree", &wt_setting)?));
            } else {
                let mut section = b"[core]\n\t".to_vec();
                section.extend(assignment(b"worktree", &wt_setting)?);
                section.push(b'\n');
                edits.push(append(config, section));
            }
            Ok((edits, ()))
        },
        |()| Ok(()),
    )?;
    edit_settings(
        repo.inner.shared(),
        b"remote",
        b"origin",
        &[
            (b"url", &module.url),
            (b"fetch", b"+refs/heads/*:refs/remotes/origin/*"),
        ],
    )?;
    project(&repo, id, detach, true, true)?;
    let gitfile = [
        b"gitdir: ",
        git_relative(&final_wt, &final_git)?.as_slice(),
        b"\n",
    ]
    .concat();
    let mut lock = LockFile::acquire_at(&wt, b".git", crate::fsx::FsyncComponent::Worktree)?;
    lock.write_all(&gitfile)?;
    lock.commit_new()?;
    wt.sync_component(crate::fsx::FsyncComponent::Worktree)?;
    failpoint("submodule.before-gitdir")?;
    drop(repo);
    if let Some(staged) = staged_git {
        staged.publish(&git_name).map_err(boxed)?;
    }
    failpoint("submodule.before-worktree")?;
    if wt_parent.lstat(&wt_name)? != before {
        return Err(changed(&module.path));
    }
    if before.is_some() {
        wt_parent.rmdir(&wt_name)?;
    }
    staged_wt.publish(&wt_name).map_err(boxed)?;
    Ok(id)
}

fn git_relative(from: &Path, to: &Path) -> Result<Vec<u8>, Error> {
    use std::path::Component;
    let from = from.components().collect::<Vec<_>>();
    let to_parts = to.components().collect::<Vec<_>>();
    let common = from
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| a == b)
        .count();
    if common == 0 {
        return Ok(native_bytes(to.as_os_str())?.to_vec());
    }
    let mut bytes = Vec::new();
    for _ in &from[common..] {
        bytes.extend_from_slice(b"../");
    }
    for part in &to_parts[common..] {
        if let Component::Normal(part) = part {
            bytes.extend_from_slice(native_bytes(part)?);
            bytes.push(b'/');
        }
    }
    if bytes.last() == Some(&b'/') {
        bytes.pop();
    }
    Ok(bytes)
}

fn fetch_target(
    repo: &Repository,
    module: &Module,
    target: Option<ObjectId>,
    update: SubmoduleUpdate<'_>,
    options: &transport::Options,
) -> Result<ObjectId, Error> {
    let target = if update.no_fetch && target.is_none() {
        let branch = module.branch.as_deref().unwrap_or(b"HEAD");
        let name = [
            b"refs/remotes/",
            repo.default_module_remote()?,
            b"/",
            branch,
        ]
        .concat();
        Some(
            repo.inner
                .exact_ref_id(&name)?
                .ok_or(store::Error::MissingRef(name))?
                .into(),
        )
    } else {
        target
    };
    if let Some(id) = target {
        match repo.inner.object_database()?.read_one(id.oid()) {
            Ok(object) if ObjectKind::from(object.kind) == ObjectKind::Commit => return Ok(id),
            Ok(_) => return Err(store_corrupt("Gitlink target is not a commit")),
            Err(store::Error::MissingObject(missing))
                if missing == id.oid() && !update.no_fetch => {}
            Err(error) => return Err(error.into()),
        }
    }
    transport::fetch_submodule(
        repo,
        transport::ModuleSelection {
            branch: module.branch.as_deref(),
            target,
            depth: update.depth,
            ..Default::default()
        },
        options,
    )
    .map_err(boxed)
}

fn tree(repo: &Repository, id: ObjectId) -> Result<Tree, Error> {
    let object = repo.inner.object_database()?.read_one(id.oid())?;
    if ObjectKind::from(object.kind) != ObjectKind::Commit {
        return Err(store_corrupt("Gitlink target is not a commit"));
    }
    Ok(repo
        .tree_entries_at(repo.inner.shared(), id)?
        .into_iter()
        .map(|row| {
            (
                row.path,
                Leaf {
                    mode: row.mode,
                    oid: row.id.oid(),
                },
            )
        })
        .collect())
}

pub(super) fn checkout_children(
    repo: Option<&Repository>,
    target: &Tree,
    force: bool,
) -> Result<Vec<(Repository, ObjectId)>, Error> {
    let mut plans = Vec::new();
    if let Some(repo) = repo {
        repo.plan_checkouts(target, force, 0, &mut plans)?;
    }
    Ok(plans)
}

impl Repository {
    fn plan_checkouts(
        &self,
        target: &Tree,
        force: bool,
        depth: usize,
        plans: &mut Vec<(Repository, ObjectId)>,
    ) -> Result<(), Error> {
        check_depth(depth)?;
        self.checkout_roots()?;
        for module in self.submodule_populated()? {
            let pin = target
                .get(&module.path)
                .filter(|pin| pin.mode == GITLINK)
                .ok_or(Error::UnsupportedCapability(
                    "recursive removal of a populated module",
                ))?;
            let child = module.repo;
            let id = ObjectId::from(pin.oid);
            let next = tree(&child, id)?;
            if !force && child.inner.head_id()? != Some(pin.oid) {
                require_clean(&child, depth)?;
            }
            child.plan_checkouts(&next, force, depth + 1, plans)?;
            plans.push((child, id));
        }
        Ok(())
    }
}

pub(super) fn project_children(plans: &[(Repository, ObjectId)], force: bool) -> Result<(), Error> {
    for (child, id) in plans {
        project(child, *id, true, force, false)?;
    }
    Ok(())
}

fn project(
    repo: &Repository,
    id: ObjectId,
    detach: bool,
    force: bool,
    fresh: bool,
) -> Result<(), Error> {
    let local = anchored_local(repo)?;
    local.preflight()?;
    let wt = local.workdir()?;
    let git = &local.git;
    let head = local.head()?;
    let old_id = repo.inner.head_id()?;
    let (snapshot, state) = snapshot(repo, git)?;
    let target = tree(repo, id)?;
    if !fresh && !force && old_id == Some(id.oid()) {
        return Ok(());
    }
    if !fresh
        && !target.values().any(|row| row.mode == GITLINK)
        && !state.entries.iter().any(|row| row.mode == GITLINK)
        && let Some(old) = old_id
        && !tree(repo, old.into())?
            .values()
            .any(|row| row.mode == GITLINK)
    {
        return local.checkout(SwitchTarget::Detached(id.to_string().as_bytes()), force);
    }
    if state
        .entries
        .iter()
        .any(|e| e.assume_valid || e.skip_worktree || e.intent_to_add || e.stage != 0)
    {
        return Err(Error::UnsupportedCapability(
            "submodule checkout with special index entries",
        ));
    }
    let source: Tree = state
        .entries
        .into_iter()
        .map(|row| {
            (
                row.path,
                Leaf {
                    mode: row.mode,
                    oid: row.id.oid(),
                },
            )
        })
        .collect();
    if !fresh
        && !force
        && let Some(old) = old_id
        && source != tree(repo, old.into())?
    {
        return Err(changed(b"submodule index"));
    }
    let files = |tree: &Tree| {
        tree.iter()
            .filter(|(_, leaf)| leaf.mode != GITLINK)
            .map(|(path, leaf)| (path.clone(), *leaf))
            .collect::<Tree>()
    };
    let before = files(&source);
    let after = files(&target);
    let paths = before.keys().chain(after.keys()).cloned().collect();
    validate_names(&local, target.keys().map(Vec::as_slice))?;
    let db = local.store.object_database()?;
    let checkout = Checkout::new(&local, Some(wt), &before, &after, &paths, !force, &db)?;
    checkout.refuse_untracked_overwrites(&before)?;
    // A module already checked out at an obsolete nested gitlink must be
    // deinitialized explicitly before that path can become a tracked file.
    for (path, leaf) in &source {
        if leaf.mode == GITLINK
            && target.get(path).is_none_or(|leaf| leaf.mode != GITLINK)
            && wt.lstat(&join(path, b".git"))?.is_some()
        {
            return Err(changed(path));
        }
    }
    let bytes = tree_index(&local, snapshot.bytes(), &target)?;
    local.sync_object(id.oid())?;
    let mut index = LockFile::acquire_at(git, b"index", crate::fsx::FsyncComponent::Index)?;
    snapshot.confirm(git)?;
    index.write_all(&bytes)?;
    index.sync_content()?;
    let apply = || {
        checkout.confirm(wt)?;
        snapshot.confirm(git)?;
        index.confirm_ownership()?;
        checkout.apply(wt, None)?;
        for (path, leaf) in &target {
            if leaf.mode == GITLINK {
                ensure_gitlink(wt, path)?;
            }
        }
        index.publish_synced()
    };
    if !detach {
        return apply();
    }
    if let Some(stack) = local.store.transport_reftable()? {
        let expected = match head {
            Head::Branch(name) => RefValue::Symbolic(name),
            Head::Detached(id) => RefValue::Direct(id.as_bytes().to_vec()),
        };
        stack
            .update_with(
                &[Change {
                    name: HEAD.to_vec(),
                    expected: Some(expected),
                    value: RefValue::Direct(id.oid().as_bytes().to_vec()),
                }],
                &[],
                || apply().map_err(crate::reftable::Error::from),
            )
            .map_err(boxed)?;
    } else {
        let mut lock = local.store.lock_ref(git, HEAD)?;
        if local.head()? != head {
            return Err(changed(HEAD));
        }
        lock.write_all(format!("{id}\n").as_bytes())?;
        lock.sync_content()?;
        apply()?;
        lock.publish_synced()?;
    }
    Ok(())
}

fn require_clean(repo: &Repository, depth: usize) -> Result<(), Error> {
    check_depth(depth)?;
    let roots = repo.module_roots()?;
    let (_, index) = snapshot(repo, roots.git)?;
    let id = repo.inner.head_id()?.ok_or_else(|| changed(HEAD))?;
    let committed = tree(repo, id.into())?;
    if index.entries.len() != committed.len()
        || index.entries.iter().any(|row| {
            row.stage != 0
                || row.skip_worktree
                || row.assume_valid
                || row.intent_to_add
                || committed
                    .get(&row.path)
                    .is_none_or(|leaf| leaf.mode != row.mode || leaf.oid != row.id.oid())
        })
    {
        return Err(changed(b"submodule index"));
    }
    let local = anchored_local(repo)?;
    let db = local.store.object_database()?;
    let files = committed
        .iter()
        .filter(|(_, leaf)| leaf.mode != GITLINK)
        .map(|(path, leaf)| (path.clone(), *leaf))
        .collect::<Tree>();
    let mut check = Checkout::new(&local, None, &files, &files, &BTreeSet::new(), true, &db)?;
    check.require_clean_tree(&local, roots.wt, &files, &db)?;
    let (exclude, attributes) = super::index::read_info_metadata(roots.common)?;
    let mut metadata =
        MetadataSnapshot::new(repo.inner.settings().ignore_case, exclude, attributes);
    let mut pending = vec![Vec::new()];
    while let Some(path) = pending.pop() {
        metadata.read_directory(roots.wt, &path)?;
        for (name, kind) in roots.wt.read_dir(&path)? {
            if path.is_empty() && name == b".git" {
                continue;
            }
            let child_path = join(&path, &name);
            match committed.get(&child_path) {
                Some(leaf) if leaf.mode == GITLINK && kind == Kind::Dir => {
                    if let Some(child) = open_child(roots.wt, roots.common, &child_path)? {
                        if roots
                            .wt
                            .lstat(&join(&child_path, b".git"))?
                            .is_some_and(|meta| meta.kind == Kind::Dir)
                            || child.inner.head_id()? != Some(leaf.oid)
                        {
                            return Err(changed(&child_path));
                        }
                        require_clean(&child, depth + 1)?;
                    } else if !roots.wt.read_dir(&child_path)?.is_empty() {
                        return Err(changed(&child_path));
                    }
                }
                Some(leaf) if leaf.mode != GITLINK && kind != Kind::Dir => {}
                None if kind == Kind::Dir
                    && committed
                        .range([child_path.as_slice(), b"/"].concat()..)
                        .next()
                        .is_some_and(|(candidate, _)| is_parent(&child_path, candidate)) =>
                {
                    pending.push(child_path);
                }
                None if metadata.is_ignored(&child_path, kind == Kind::Dir)? => {}
                None if kind == Kind::Dir => {
                    // Untracked directories that are not themselves ignored are
                    // clean if empty or containing only gitignored entries,
                    // provided they do not contain an embedded repository.
                    if roots.wt.lstat(&join(&child_path, b".git"))?.is_some() {
                        return Err(changed(&child_path));
                    }
                    pending.push(child_path);
                }
                _ => return Err(changed(&child_path)),
            }
        }
    }
    Ok(())
}

fn remove_checkout(roots: &Roots<'_>, module: &Module, child: Repository) -> Result<(), Error> {
    clear_checkout(roots.wt, &module.path, child)?;
    if !roots.wt.mkdir(&module.path)? {
        return Err(changed(&module.path));
    }
    roots
        .wt
        .sync_component(crate::fsx::FsyncComponent::Worktree)?;
    failpoint("submodule.deinit-before-config")?;
    Ok(())
}

fn refuse_embedded_gitdirs(worktree: &Anchor) -> Result<(), Error> {
    // Even --force must preserve embedded repository metadata.
    let mut pending = vec![Vec::new()];
    while let Some(dir) = pending.pop() {
        for (name, kind) in worktree.read_dir(&dir)? {
            if kind == Kind::Dir {
                if name.eq_ignore_ascii_case(b".git") {
                    return Err(Error::UnsupportedCapability(
                        "embedded submodule git directory",
                    ));
                }
                pending.push(join(&dir, &name));
            }
        }
    }
    Ok(())
}

/// Validate a module before a regular file takes its place. Untracked
/// contents, a different HEAD and embedded metadata all block replacement.
pub(super) fn replaceable_checkout(
    wt: &Anchor,
    common: &Anchor,
    path: &[u8],
    pin: ObjectId,
) -> Result<Option<Repository>, Error> {
    let Some(child) = open_child(wt, common, path)? else {
        if wt.lstat(path)?.is_some() && !wt.read_dir(path)?.is_empty() {
            return Err(changed(path));
        }
        return Ok(None);
    };
    if child.inner.head_id()? != Some(pin.oid()) {
        return Err(changed(path));
    }
    refuse_embedded_gitdirs(&wt.sub(path)?)?;
    require_clean(&child, 0)?;
    Ok(Some(child))
}

pub(super) fn clear_checkout(wt: &Anchor, path: &[u8], child: Repository) -> Result<(), Error> {
    let worktree = child.inner.worktree_anchor().ok_or_else(|| changed(path))?;
    let id = worktree.id()?;
    refuse_embedded_gitdirs(worktree)?;
    let stash = PrivateDir::new(wt, ".rgit-deinit-").map_err(boxed)?;
    let trash = stash.anchor().map_err(boxed)?;
    if wt.lstat(path)?.is_none_or(|meta| meta.id != id) {
        return Err(changed(path));
    }

    drop(child);
    wt.rename_to(path, &trash, b"checkout")?;
    let verify = || {
        let meta = trash.lstat(b"checkout")?.ok_or_else(|| changed(path))?;
        if meta.id != id || meta.kind != Kind::Dir {
            return Err(changed(path));
        }
        refuse_embedded_gitdirs(&trash.sub(b"checkout")?)
    };
    if let Err(error) = verify() {
        if trash.rename_to(b"checkout", wt, path).is_err() {
            // A competing writer holds the original name. Keep the moved
            // directory intact so it can be restored without losing data.
            std::mem::forget(stash);
        }
        return Err(error);
    }
    wt.sync_component(crate::fsx::FsyncComponent::Worktree)?;
    Ok(())
}
