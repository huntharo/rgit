use crate::{
    Error,
    branch_query::{fetch_mappings, remotes, short_ref},
    store::config::Config,
};

use super::{
    branch::{HEAD, Head, LocalRepository, WorkflowError, boxed, branch_name},
    config::{Edit, append, assignment, header},
};

#[derive(Debug, Eq, PartialEq)]
pub enum BranchUpstreamOutcome {
    Set(Vec<u8>),
    Unset,
    SelfTracking,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CheckoutTracking {
    #[default]
    Auto,
    Direct,
    Inherit,
    Disabled,
}

pub(super) struct Tracking {
    pub remote: Vec<u8>,
    pub source: Vec<u8>,
    pub display: Vec<u8>,
}

enum TrackingResolution {
    Upstream(Tracking),
    SelfTracking,
}

impl crate::Repository {
    /// A push can track several branches, including ones other than HEAD.
    /// Commit the successful mappings together under one config lock.
    pub(crate) fn record_push_upstreams(
        &self,
        remote: &[u8],
        branches: &std::collections::BTreeMap<&[u8], &[u8]>,
    ) -> Result<(), Error> {
        super::config::edit_at(
            self.inner.shared(),
            |config| {
                let mut edits = Vec::new();
                for (entry, range) in config.entries().iter().zip(&config.variables) {
                    if entry.section.as_ref() == b"branch"
                        && entry
                            .subsection
                            .as_deref()
                            .is_some_and(|name| branches.contains_key(name))
                        && matches!(entry.name.as_slice(), b"remote" | b"merge")
                    {
                        edits.push((range.clone(), Vec::new()));
                    }
                }
                let mut sections = Vec::new();
                for (&branch, &source) in branches {
                    sections.extend(tracking_section(branch, remote, source)?);
                }
                edits.push(append(config, sections));
                Ok((edits, ()))
            },
            |()| Ok(()),
        )?;
        Ok(())
    }

    /// Fetch records the advertised source even when the named remote
    /// has no tracking destination for it.
    pub(crate) fn record_fetch_upstream(
        &self,
        head: &[u8],
        remote: &[u8],
        source: &[u8],
    ) -> Result<(), Error> {
        let Some(branch) = head.strip_prefix(b"refs/heads/") else {
            return Ok(());
        };
        let tracking = Tracking {
            remote: remote.to_vec(),
            source: source.to_vec(),
            display: Vec::new(),
        };
        let _lock = if self.inner.format().reftable {
            None
        } else {
            Some(self.inner.lock_ref(self.inner.git_anchor(), HEAD)?)
        };
        super::config::edit_at(
            self.inner.shared(),
            |config| Ok((tracking_edits(config, branch, Some(&tracking))?, ())),
            |()| {
                if self.inner.head_reference()?.0.as_deref() != Some(head) {
                    return Err(WorkflowError::Conflict(HEAD.to_vec()).into());
                }
                Ok(())
            },
        )?;
        Ok(())
    }
}

impl LocalRepository {
    pub fn discover_ergonomics(path: &std::path::Path) -> Result<Self, Error> {
        Self::from_store(crate::store::Repository::discover_transport(path)?)
    }

    pub fn prior_branch_name(&self, name: &[u8]) -> Result<Vec<u8>, Error> {
        Ok(self
            .store
            .checkout_alias(name)?
            .unwrap_or_else(|| name.to_vec()))
    }

    pub fn branch_upstream(
        &self,
        branch: Option<&[u8]>,
        named: Option<&[u8]>,
    ) -> Result<(Vec<u8>, BranchUpstreamOutcome), Error> {
        let full = match branch {
            Some(branch) => branch_name(branch)?,
            None => match self.head()? {
                Head::Branch(name) => name,
                Head::Detached(_) => {
                    return Err(WorkflowError::Malformed("detached HEAD has no branch").into());
                }
            },
        };
        let id = self
            .direct_ref(&full)?
            .ok_or_else(|| WorkflowError::MissingBranch(full.clone()))?;
        let short = short_ref(&full);
        let _head = if self.store.format().reftable {
            None
        } else {
            Some(self.store.lock_ref(&self.git, HEAD)?)
        };
        let self_tracking = std::cell::Cell::new(false);
        let tracking = self.edit_config_with(
            |config| {
                let tracking = match named
                    .map(|name| self.find_tracking(config, name, &full))
                    .transpose()?
                {
                    Some(TrackingResolution::Upstream(tracking)) => Some(tracking),
                    Some(TrackingResolution::SelfTracking) => {
                        self_tracking.set(true);
                        return Ok((Vec::new(), None));
                    }
                    None => None,
                };
                let edits = tracking_edits(config, short, tracking.as_ref())?;
                Ok((edits, tracking))
            },
            |tracking| {
                self.check_branch(&full, Some(id))?;
                if let Some(tracking) = tracking {
                    let destination = if tracking.remote == b"." {
                        Some(tracking.source)
                    } else {
                        crate::branch_query::fetch_destination(
                            self.store.config(),
                            &tracking.remote,
                            &tracking.source,
                        )
                    };
                    if let Some(destination) = destination
                        && self.store.exact_ref_id(&destination)?.is_none()
                    {
                        return Err(WorkflowError::MissingBranch(destination).into());
                    }
                }
                Ok(())
            },
        )?;
        if self_tracking.get() {
            return Ok((short.to_vec(), BranchUpstreamOutcome::SelfTracking));
        }
        if !tracking {
            return Err(WorkflowError::Malformed("branch has no upstream information").into());
        }
        let outcome = match named {
            Some(name) => match self.find_tracking(self.store.config(), name, &full)? {
                TrackingResolution::Upstream(tracking) => {
                    BranchUpstreamOutcome::Set(tracking.display)
                }
                TrackingResolution::SelfTracking => BranchUpstreamOutcome::SelfTracking,
            },
            None => BranchUpstreamOutcome::Unset,
        };
        Ok((short.to_vec(), outcome))
    }

    fn find_tracking(
        &self,
        config: &Config,
        name: &[u8],
        branch: &[u8],
    ) -> Result<TrackingResolution, Error> {
        self.lookup_tracking(config, name, branch)?
            .ok_or_else(|| WorkflowError::MissingBranch(name.to_vec()).into())
    }

    fn lookup_tracking(
        &self,
        config: &Config,
        name: &[u8],
        branch: &[u8],
    ) -> Result<Option<TrackingResolution>, Error> {
        let mut candidates = Vec::new();
        if name.starts_with(b"refs/") {
            candidates.push(name.to_vec());
        } else {
            for prefix in [b"refs/".as_slice(), b"refs/heads/", b"refs/remotes/"] {
                candidates.push([prefix, name].concat());
            }
            candidates.push([b"refs/remotes/".as_slice(), name, b"/HEAD"].concat());
        }
        for candidate in candidates {
            if rgit_kernel::refname::validate_refname(&candidate).is_err()
                || self.store.exact_ref_id(&candidate)?.is_none()
            {
                continue;
            }
            let full = self
                .store
                .symbolic_reference(&candidate, true)?
                .unwrap_or(candidate);
            if full == branch {
                return Ok(Some(TrackingResolution::SelfTracking));
            }
            if full.starts_with(b"refs/heads/") {
                return Ok(Some(TrackingResolution::Upstream(Tracking {
                    remote: b".".to_vec(),
                    display: short_ref(&full).to_vec(),
                    source: full,
                })));
            }
            let mut mappings = remotes(config).flat_map(|remote| {
                fetch_mappings(config, remote, &full, true).map(move |source| (remote, source))
            });
            if let Some((remote, source)) = mappings.next() {
                if mappings.next().is_some() {
                    return Err(WorkflowError::Conflict(full.clone()).into());
                }
                return Ok(Some(TrackingResolution::Upstream(Tracking {
                    remote: remote.to_vec(),
                    source,
                    display: short_ref(&full).to_vec(),
                })));
            }
        }
        Ok(None)
    }

    pub fn tracking_branch_name(&self, start: &[u8]) -> Result<Vec<u8>, Error> {
        if let TrackingResolution::Upstream(upstream) =
            self.find_tracking(self.store.config(), start, b"")?
            && upstream.remote != b"."
            && let Some(short) = upstream.source.strip_prefix(b"refs/heads/")
        {
            return Ok(short.to_vec());
        }
        Err(WorkflowError::Malformed("missing branch name for --track").into())
    }

    pub(super) fn checkout_tracking(
        &self,
        branch: &[u8],
        start: &[u8],
        mode: CheckoutTracking,
    ) -> Result<Option<Tracking>, Error> {
        let config = self.store.config();
        let auto = config.get(b"branch", None, b"autosetupmerge");
        let setting = auto.and_then(|e| e.value.as_deref()).unwrap_or(b"true");
        let inherit = mode == CheckoutTracking::Inherit
            || (mode == CheckoutTracking::Auto && setting.eq_ignore_ascii_case(b"inherit"));
        let always = setting.eq_ignore_ascii_case(b"always");
        let simple = setting.eq_ignore_ascii_case(b"simple");
        if mode == CheckoutTracking::Disabled
            || (mode == CheckoutTracking::Auto
                && !inherit
                && !always
                && !simple
                && !auto
                    .map(|e| e.boolean())
                    .transpose()
                    .map_err(boxed)?
                    .unwrap_or(true))
        {
            return Ok(None);
        }
        let current;
        let upstream = if matches!(start, b"HEAD" | b"@") {
            current = self.head()?;
            match &current {
                Head::Branch(name) => name.as_slice(),
                Head::Detached(_) if mode == CheckoutTracking::Auto => return Ok(None),
                Head::Detached(_) => {
                    return Err(WorkflowError::Malformed("cannot track detached HEAD").into());
                }
            }
        } else {
            start
        };
        let Some(resolved) = self.lookup_tracking(config, upstream, branch)? else {
            return if mode == CheckoutTracking::Auto {
                Ok(None)
            } else {
                Err(WorkflowError::MissingBranch(start.to_vec()).into())
            };
        };
        let TrackingResolution::Upstream(tracking) = resolved else {
            return Ok(None);
        };
        if inherit {
            if tracking.remote != b"." {
                return Ok(None);
            }
            let value = |key: &[u8]| {
                config
                    .get(b"branch", Some(&tracking.display), key)
                    .and_then(|entry| entry.value.clone())
            };
            let (Some(remote), Some(source)) = (value(b"remote"), value(b"merge")) else {
                return Ok(None);
            };
            return Ok(Some(Tracking {
                remote,
                source,
                display: tracking.display,
            }));
        }
        if mode == CheckoutTracking::Auto
            && !always
            && (tracking.remote == b"." || simple && tracking.source != branch)
        {
            return Ok(None);
        }
        Ok(Some(tracking))
    }

    pub(super) fn guessed_tracking(
        &self,
        branch: &[u8],
    ) -> Result<Option<(Tracking, Vec<u8>)>, Error> {
        let source = branch_name(branch)?;
        let config = self.store.config();
        let preferred = config
            .get(b"checkout", None, b"defaultremote")
            .and_then(|entry| entry.value.as_deref());
        let mut found = Vec::new();
        for remote in remotes(config) {
            for dest in fetch_mappings(config, remote, &source, false) {
                if self.store.exact_ref_id(&dest).map_err(boxed)?.is_some() {
                    let tracking = Tracking {
                        remote: remote.to_vec(),
                        source: source.clone(),
                        display: short_ref(&dest).to_vec(),
                    };
                    if preferred == Some(remote) {
                        return Ok(Some((tracking, dest)));
                    }
                    found.push((tracking, dest));
                    break;
                }
            }
        }
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.pop()),
            _ => Err(WorkflowError::Conflict(source).into()),
        }
    }
}

fn tracking_section(branch: &[u8], remote: &[u8], source: &[u8]) -> Result<Vec<u8>, Error> {
    let mut section = header(b"branch", Some(branch))?;
    for (key, value) in [(b"remote".as_slice(), remote), (b"merge", source)] {
        section.push(b'\n');
        section.push(b'\t');
        section.extend_from_slice(&assignment(key, value)?);
    }
    section.push(b'\n');
    Ok(section)
}

pub(super) fn tracking_edits(
    config: &Config,
    branch: &[u8],
    tracking: Option<&Tracking>,
) -> Result<Vec<Edit>, Error> {
    let mut edits = Vec::new();
    for (entry, range) in config.entries().iter().zip(&config.variables) {
        if entry.section.as_ref() == b"branch"
            && entry.subsection.as_deref() == Some(branch)
            && matches!(entry.name.as_slice(), b"remote" | b"merge")
        {
            edits.push((range.clone(), Vec::new()));
        }
    }
    if let Some(tracking) = tracking {
        let section = tracking_section(branch, &tracking.remote, &tracking.source)?;
        edits.push(append(config, section));
    }
    Ok(edits)
}

impl LocalRepository {
    /// Resolve tracking before creating the branch. For a tracked branch,
    /// validate and lock the config update before publishing the ref.
    pub fn create_tracking_branch(
        &self,
        name: &[u8],
        start: &[u8],
        mode: CheckoutTracking,
    ) -> Result<Option<Vec<u8>>, Error> {
        let full = branch_name(name)?;
        let Some(tracking) = self.checkout_tracking(&full, start, mode)? else {
            self.create_branch_ergonomic(name, start)?;
            return Ok(None);
        };
        self.edit_config_with(
            |config| Ok((tracking_edits(config, name, Some(&tracking))?, ())),
            |()| self.create_branch_ergonomic(name, start),
        )?;
        Ok(Some(tracking.display))
    }

    pub fn create_branch_ergonomic(&self, name: &[u8], start: &[u8]) -> Result<(), Error> {
        let Some(stack) = self.store.transport_reftable()? else {
            return self.create_branch(name, start);
        };
        self.preflight()?;
        let id = self.resolve_commit(start)?;
        let db = self.store.object_database()?;
        self.sync_object(id)?;
        super::ReftableBranches::new(&stack, &db).create(
            name,
            id,
            self.table_log(b"branch: created")?,
        )
    }

    pub fn delete_branch_ergonomic(
        &self,
        name: &[u8],
        force: bool,
    ) -> Result<crate::ObjectId, Error> {
        let mut deleted = None;
        let edited = self.edit_config_with(
            |config| {
                let mut edits = Vec::new();
                for ((section, subsection), range) in &config.headers {
                    if section.eq_ignore_ascii_case(b"branch")
                        && subsection.as_deref() == Some(name)
                    {
                        edits.push((range.clone(), Vec::new()));
                    }
                }
                for (entry, range) in config.entries().iter().zip(&config.variables) {
                    if entry.section.as_ref() == b"branch"
                        && entry.subsection.as_deref() == Some(name)
                    {
                        edits.push((range.clone(), Vec::new()));
                    }
                }
                Ok((edits, ()))
            },
            |()| {
                deleted = Some(self.delete_local_branch(name, force)?);
                Ok(())
            },
        )?;
        let id = if edited {
            deleted.ok_or(WorkflowError::Malformed("branch deletion"))?
        } else {
            self.delete_local_branch(name, force)?
        };
        Ok(id.into())
    }

    fn delete_local_branch(&self, name: &[u8], force: bool) -> Result<crate::store::Oid, Error> {
        let Some(stack) = self.store.transport_reftable()? else {
            return self.delete_branch(name, force);
        };
        self.preflight()?;
        let _guard = self.worktrees_lock()?;
        self.require_unused(&branch_name(name)?, false)?;
        let db = self.store.object_database()?;
        super::ReftableBranches::new(&stack, &db).delete_checked(
            name,
            force,
            self.hash(),
            self.table_log(b"branch: deleted")?,
            |id| self.merged_upstream(name, id),
        )
    }

    pub fn rename_branch_ergonomic(&self, old: Option<&[u8]>, new: &[u8]) -> Result<(), Error> {
        self.move_branch(old, new, false)
    }

    pub(super) fn table_log(&self, message: &[u8]) -> Result<crate::reftable::LogUpdate, Error> {
        let signature = self.log_identity()?;
        Ok(crate::reftable::LogUpdate {
            old: vec![0; self.hash().byte_len()],
            new: vec![0; self.hash().byte_len()],
            name: signature.name,
            email: signature.email,
            seconds: u64::try_from(signature.seconds).map_err(boxed)?,
            offset_hhmm: 0,
            message: message.to_vec(),
        })
    }
}
